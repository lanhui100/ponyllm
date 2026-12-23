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


mod keys;
pub(crate) mod models;
mod oauth_and_upstream;
mod plugins;
mod providers;
mod quota;
mod routing_and_users;
pub(crate) mod types;
pub use types::ModelTestView;
#[cfg(test)]
mod tests;

pub use keys::*;
pub use models::*;
pub use oauth_and_upstream::*;
pub use plugins::*;
pub use providers::*;
pub use quota::*;
pub use routing_and_users::*;
pub use types::*;

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct AntigravityAuthUrlQuery {
    pub redirect_uri: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AntigravityAuthUrlView {
    pub auth_url: String,
    pub redirect_uri: String,
    pub state: String,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct AntigravityPendingQuery {
    pub state: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AntigravityPendingView {
    pub state: String,
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProxyStatusView {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    pub proxy_type: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    pub hint: String,
}

#[derive(Debug, Deserialize)]
pub struct OAuth2CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AuthorizeAntigravityPayload {
    pub code_or_url: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub priority: Option<u32>,
    #[serde(default)]
    pub weight: Option<u32>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AuthorizeAntigravityResponse {
    pub provider: String,
    pub id: String,
    pub email: Option<String>,
    pub config_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<Vec<AntigravityQuotaItemView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_groups: Option<Vec<AntigravityQuotaGroupView>>,
}

// ---------- helpers ----------

/// C1 (Phase-2b): surface the EXPLICIT `config.auth_mode`, never infer from
/// `api_key` emptiness — an explicit open+key deployment is `open`, and a
/// secured deployment with an empty key is `secured` (fail-closed).
fn auth_mode(state: &AppState) -> &'static str {
    state.config.read().auth_mode.as_str()
}

/// Admin-layer fast-degradation budget (Phase 3 + B021): regardless of the
/// store's own read/write timeouts, an admin request must degrade to 503 within
/// this budget so the web console never hangs while the K8s control plane is
/// down.
///
/// B021 (2026-10-24): 实测真实写路径（Secret JSON Merge PATCH + resourceVersion
/// CAS）fast path 约 100–400ms，但 k8s API 在 etcd fsync / 并发 apply / 冷启动尾
/// 延迟下可瞬时 >1s，导致并发双写测试观测到双 503 `admin_store_degraded`
/// （1059ms > 1000ms 预算）。1s 对"load + save 两步"没有余量。实测 2s 仍偶发命中
/// 尾延迟（k8s PATCH + etcd fsync 在并发/冷启动时可 >2s），故进一步上调至 4s ——
/// 仍远小于 store 自身 kube 超时 5s（DEFAULT_KUBE_*_TIMEOUT）与 web 控制台预算
/// （10s+），把 503 留给"真离线"，用 `Retry-After` 引导瞬时降级退避。
const ADMIN_STORE_DEGRADE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// Outcome of the admin fast-degradation guard: the store call either settled
/// (possibly with a backend error the caller maps) or was cut short by the
/// degradation budget (control plane unresponsive).
enum AdminStoreGuard<T> {
    /// The store future settled; `Err` holds the store-level error.
    Settled(T),
    /// The degradation budget elapsed first — the control plane is
    /// effectively offline; answer 503 without waiting longer.
    Degraded,
}

/// Wrap a config-store future with the admin fast-degradation guard. When the
/// underlying store call does not settle within
/// [`ADMIN_STORE_DEGRADE_TIMEOUT`], the admin layer is told to answer HTTP 503
/// `admin_store_degraded` immediately instead of waiting for the store's own
/// (longer) timeout — the "1 秒内快速返回 503 降级响应" contract.
async fn admin_store_guarded<T, F>(
    fut: F,
) -> AdminStoreGuard<Result<T, crate::admin_store::ConfigStoreError>>
where
    F: std::future::Future<Output = Result<T, crate::admin_store::ConfigStoreError>>,
{
    match tokio::time::timeout(ADMIN_STORE_DEGRADE_TIMEOUT, fut).await {
        Err(_elapsed) => {
            tracing::warn!(
                budget_ms = ADMIN_STORE_DEGRADE_TIMEOUT.as_millis() as u64,
                "admin config store operation exceeded fast-degradation budget; answering 503 (control plane offline?)"
            );
            AdminStoreGuard::Degraded
        }
        Ok(inner) => AdminStoreGuard::Settled(inner),
    }
}

/// Shared mapping of store-level errors to degraded HTTP responses (load path).
fn store_error_to_response(e: crate::admin_store::ConfigStoreError) -> axum::response::Response {
    tracing::error!(%e, "config store load failed");
    match e {
        crate::admin_store::ConfigStoreError::NotFound(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": "config truth source missing (Secret deleted?)", "code": "config_store_unavailable"}})),
        )
            .into_response(),
        crate::admin_store::ConfigStoreError::Timeout { operation, duration } => {
            tracing::warn!(%operation, ?duration, "admin config store load timed out");
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error": {"message": "config store operation timed out (control plane offline)", "code": "config_store_timeout"}})),
            )
                .into_response()
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": {"message": "config store load failed", "code": "admin_store_load_failed"}})),
        )
            .into_response(),
    }
}

/// 503 degradation response when the admin fast-degradation budget elapses.
/// B021: 携带 `Retry-After: 1`，提示客户端/调测方瞬时降级可短退避后重试
/// （并发写下的 503 属合法 fail-fast，非永久故障）。
fn store_degraded_response() -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("Retry-After", "1")],
        Json(json!({"error": {"message": "config store degraded: control plane unresponsive", "code": "admin_store_degraded"}})),
    )
        .into_response()
}

pub(crate) async fn load_store_config(
    state: &AppState,
) -> Result<(ConfigFile, crate::admin_store::ConfigVersion), axum::response::Response> {
    let store = state.config_store.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": "config store unavailable (embedded build)", "code": "admin_store_unavailable"}})),
        )
            .into_response()
    })?;
    match admin_store_guarded(store.load()).await {
        AdminStoreGuard::Degraded => Err(store_degraded_response()),
        AdminStoreGuard::Settled(Ok(result)) => Ok(result),
        AdminStoreGuard::Settled(Err(e)) => Err(store_error_to_response(e)),
    }
}

pub(crate) async fn save_store_config(
    state: &AppState,
    cfg: &mut ConfigFile,
    store_version: &crate::admin_store::ConfigVersion,
) -> Result<u64, axum::response::Response> {
    let store = state.config_store.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": "config store unavailable (embedded build)", "code": "admin_store_unavailable"}})),
        )
            .into_response()
    })?;
    cfg.config_version += 1;
    match admin_store_guarded(store.save(cfg, store_version)).await {
        AdminStoreGuard::Degraded => Err(store_degraded_response()),
        AdminStoreGuard::Settled(Err(e)) => {
            tracing::error!(%e, "config store save failed");
            Err(match e {
                crate::admin_store::ConfigStoreError::Conflict { .. } => {
                    // Optimistic-concurrency race against another writer (second
                    // replica, refresh write-back, or an external Secret patch):
                    // surface the existing If-Match 412 precondition_failed
                    // contract so web clients retry with the fresh version.
                    state.metrics.record_admin_save_conflict();
                    tracing::warn!("config store version conflict mapped to 412");
                    (
                        StatusCode::PRECONDITION_FAILED,
                        Json(json!({
                            "error": {
                                "message": "config store version conflict: concurrent writer updated the configuration; reload and retry",
                                "code": "precondition_failed"
                            }
                        })),
                    )
                        .into_response()
                }
                crate::admin_store::ConfigStoreError::NotFound(_) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": {"message": "config truth source missing (Secret deleted?)", "code": "config_store_unavailable"}})),
                )
                    .into_response(),
                crate::admin_store::ConfigStoreError::Timeout { operation, duration } => {
                    tracing::warn!(%operation, ?duration, "admin config store save timed out");
                    (
                        StatusCode::GATEWAY_TIMEOUT,
                        Json(json!({"error": {"message": "config store operation timed out (control plane offline)", "code": "config_store_timeout"}})),
                    )
                        .into_response()
                }
                _ => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": {"message": "config store save failed", "code": "admin_store_save_failed"}})),
                )
                    .into_response(),
            })
        }
        AdminStoreGuard::Settled(Ok(())) => Ok(cfg.config_version),
    }
}

pub(crate) fn check_admin_write_enabled(state: &AppState) -> Result<(), axum::response::Response> {
    if !state.config.read().admin_write_enabled {
        tracing::warn!("admin write operation rejected: admin_write_enabled is false");
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "message": "admin write operations are disabled",
                    "code": "admin_write_disabled"
                }
            })),
        )
            .into_response());
    }
    Ok(())
}

pub(crate) fn check_if_match(
    headers: &HeaderMap,
    current_version: u64,
) -> Result<(), axum::response::Response> {
    let if_match_val = headers.get(header::IF_MATCH).and_then(|h| h.to_str().ok());

    let Some(raw) = if_match_val else {
        return Err((
            StatusCode::PRECONDITION_FAILED,
            Json(json!({
                "error": {
                    "message": "missing If-Match header",
                    "code": "precondition_failed"
                }
            })),
        )
            .into_response());
    };

    let trimmed = raw.trim().trim_matches('"');
    if trimmed == "*" {
        return Ok(());
    }

    match trimmed.parse::<u64>() {
        Ok(v) if v == current_version => Ok(()),
        _ => {
            tracing::warn!(
                current_version,
                if_match = %raw,
                "precondition failed: If-Match version conflict"
            );
            Err((
                StatusCode::PRECONDITION_FAILED,
                Json(json!({
                    "error": {
                        "message": format!(
                            "config version conflict: current is {}, If-Match specified {}",
                            current_version, raw
                        ),
                        "code": "precondition_failed"
                    }
                })),
            )
                .into_response())
        }
    }
}

/// G3: `If-Match: *` wildcard policy from `gateway.admin_allow_wildcard_if_match`.
///
/// Defaults to `true` (84 pre-existing tests and the web console's optimistic
/// `*` writes rely on it). When the operator sets it to `false`, a wildcard
/// precondition is refused with 412 so callers must send the real
/// `config_version` — the whole point of the gate is that a wildcard write can
/// no longer silently clobber a configuration somebody else just changed.
///
/// Note the wildcard is matched *after* stripping quotes and surrounding
/// whitespace: `" * "` reaches the wire verbatim from some HTTP clients and
/// must not become a bypass.
pub(crate) fn check_if_match_with_policy(
    headers: &HeaderMap,
    current_version: u64,
    allow_wildcard: bool,
) -> Result<(), axum::response::Response> {
    if if_match_uses_wildcard(headers) {
        if allow_wildcard {
            return Ok(());
        }
        tracing::warn!(
            current_version,
            "precondition failed: wildcard If-Match is disabled by gateway.admin_allow_wildcard_if_match"
        );
        return Err((
            StatusCode::PRECONDITION_FAILED,
            Json(json!({
                "error": {
                    "message": "wildcard If-Match is disabled; send the numeric config_version",
                    "code": "precondition_failed"
                }
            })),
        )
            .into_response());
    }
    check_if_match(headers, current_version)
}

/// True when the request's `If-Match` is the `*` wildcard, tolerating the
/// quoting/whitespace shapes clients send (`*`, `"*"`, `" * "`).
pub(crate) fn if_match_uses_wildcard(headers: &HeaderMap) -> bool {
    headers
        .get(header::IF_MATCH)
        .and_then(|h| h.to_str().ok())
        .map(|raw| raw.trim().trim_matches('"').trim() == "*")
        .unwrap_or(false)
}

/// G4: `detail.wildcard_if_match` marker — an allowed `*` write is still worth
/// recording, because it is the shape the contract asks operators to stop using.
fn wildcard_marker(headers: &HeaderMap) -> bool {
    if_match_uses_wildcard(headers)
}

/// G2: reject an admin-write target URL whose host is a known SSRF probe target.
///
/// Returns the ready-made 400 response body so every call site (provider
/// base_url/chat_url/responses_url/messages_url, model base_url) reports the
/// identical contract shape. This MUST run before [`crate::egress::check_probe_url_fast`]:
/// an egress-target domain is never exempted by `PONYLLM_PROBE_ALLOWLIST`.
fn probe_target_blocked(label: &str, url: &str) -> Option<axum::response::Response> {
    // Malformed URLs are left to the existing validators: they produce a more
    // precise error than "not a probe target".
    let host = crate::egress::parse_host(url).ok()?;
    let root = crate::egress::probe_target_blacklisted(&host)?;
    tracing::warn!(
        target = %host,
        root,
        label,
        "admin write rejected: SSRF probe target domain"
    );
    Some(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": format!(
                        "{label} blocked by egress policy: '{host}' is a known SSRF probe target domain ({root})"
                    ),
                    "code": "egress_blocked"
                }
            })),
        )
            .into_response(),
    )
}

/// G4: append one audit line for a business write that has already succeeded.
///
/// Failures only warn — see [`crate::admin_audit::append_admin_audit`] — because
/// the write it describes is committed by the time this runs.
pub(crate) fn write_admin_audit(
    state: &AppState,
    headers: &HeaderMap,
    action: &str,
    target: &str,
    config_version_before: u64,
    config_version_after: u64,
    detail: serde_json::Value,
) {
    let Some(dir) = admin_audit_dir(state) else {
        return;
    };
    let record = crate::admin_audit::AdminAuditRecord {
        ts_ms: crate::admin_audit::now_ms(),
        action: action.to_string(),
        actor: crate::admin_audit::actor_from_headers(headers),
        source_ip: crate::admin_audit::source_ip_from_headers(headers),
        target: target.to_string(),
        config_version_before,
        config_version_after,
        detail,
    };
    crate::admin_audit::append_admin_audit(&dir, &record);
}

/// G4: the directory the audit trail is appended to.
///
/// Resolution order:
/// 1. `PONYLLM_ADMIN_AUDIT_DIR` — explicit override. Cluster deployments use
///    this because the Kubernetes Secret backend has no local config file: the
///    Secret has no `admin-audit` sibling, so without an override there is
///    nowhere to append and the record would be silently dropped. The
///    deployment mounts a durable volume here.
/// 2. The store's own `config_dir()` — the file backend answers with the config
///    file's parent; in-memory backends answer `None`.
/// 3. `None` — audit persistence disabled; business writes are unaffected.
pub fn resolve_audit_dir(
    env_override: Option<std::ffi::OsString>,
    store_dir: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if let Some(raw) = env_override {
        let path = std::path::PathBuf::from(raw);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    store_dir
}

fn admin_audit_dir(state: &AppState) -> Option<std::path::PathBuf> {
    resolve_audit_dir(
        std::env::var_os("PONYLLM_ADMIN_AUDIT_DIR"),
        state.config_store.as_ref().and_then(|s| s.config_dir()),
    )
}

fn key_state_name(state: ponyllm_core::pool::KeyState) -> &'static str {
    use ponyllm_core::pool::KeyState::*;
    match state {
        Active => "active",
        CoolingDown => "cooling_down",
        Disabled => "disabled",
    }
}

fn bind_of(state: &AppState) -> String {
    state.config.read().bind_addr.clone()
}

fn parse_protocol_opt(s: &str) -> Option<UpstreamProtocol> {
    match s.trim().to_ascii_lowercase().as_str() {
        "chat" | "openai" => Some(UpstreamProtocol::Chat),
        "anthropic" | "messages" => Some(UpstreamProtocol::Anthropic),
        "responses" => Some(UpstreamProtocol::Responses),
        "gemini" | "google" | "generativelanguage" | "aistudio" => Some(UpstreamProtocol::Gemini),
        "antigravity" | "agy" => Some(UpstreamProtocol::Antigravity),
        "systemone" | "system_one" | "system-one" => Some(UpstreamProtocol::Systemone),
        _ => None,
    }
}

fn parse_tier(s: &str) -> ModelTier {
    match s.trim().to_ascii_lowercase().as_str() {
        "light" | "l" | "fast" => ModelTier::Light,
        "standard" | "s" | "smart" => ModelTier::Standard,
        "flagship" | "f" | "large" => ModelTier::Flagship,
        _ => ModelTier::Standard,
    }
}

fn parse_effort_opt(s: &str) -> Option<ponyllm_protocol::common::ReasoningEffort> {
    ponyllm_protocol::common::ReasoningEffort::from_str_loose(s)
}

fn parse_pool_strategy(s: &str) -> ponyllm_core::pool::RoutingStrategy {
    match s.trim().to_ascii_lowercase().as_str() {
        "priority" => ponyllm_core::pool::RoutingStrategy::Priority,
        "weighted_round_robin" | "weighted" => {
            ponyllm_core::pool::RoutingStrategy::WeightedRoundRobin
        }
        "round_robin" => ponyllm_core::pool::RoutingStrategy::RoundRobin,
        // Sticky default: unknown/empty values pin to the primary key so
        // upstream prompt-cache affinity and quota depth are preserved.
        // Warn loudly: a typo must not silently concentrate load.
        unknown => {
            tracing::warn!(
                strategy = %s,
                "unknown pool strategy '{unknown}', falling back to sticky priority; \
                 use priority|round_robin|weighted explicitly"
            );
            ponyllm_core::pool::RoutingStrategy::Priority
        }
    }
}

fn attach_rotation_hook(
    state: &AppState,
    provider_name: &str,
    mgr: &Arc<ponyllm_core::pool::AntigravityTokenManager>,
) {
    state.attach_antigravity_rotation_hook(provider_name, mgr);
}

/// Build a live pool entry from a stored key (P0-4). Antigravity
/// credentials must go through their `TokenManager` — constructing a
/// static bearer from refresh JSON both breaks auth and sends the raw
/// refresh material as an `Authorization` header. Mirrors the CLI serve
/// path; every hot pool mutation (create-key, delete-rebuild) uses it.
fn build_pool_entry(
    state: &AppState,
    provider_name: &str,
    p_sec: &ProviderSection,
    key: &KeySection,
) -> ApiKeyEntry {
    if key.is_antigravity(p_sec.default_protocol, provider_name) {
        if let Ok(cred) = key.to_antigravity_credential() {
            let mgr = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
                &key.id,
                cred,
                state.http_client_for_provider(provider_name),
            ));
            attach_rotation_hook(state, provider_name, &mgr);
            return ApiKeyEntry::new_antigravity(&key.id, mgr, key.priority, key.weight)
                .with_account_id(key.account_id.clone())
                .with_off_until(key.off_until);
        }
        tracing::warn!(
            provider = %provider_name,
            key_id = %key.id,
            "stored key looks like Antigravity but credential parse failed; falling back to static entry"
        );
    }
    ApiKeyEntry::new(&key.id, &key.api_key, key.priority, key.weight)
        .with_account_id(key.account_id.clone())
        .with_off_until(key.off_until)
}

// ---------- handlers ----------


#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        description = "ponyllm gateway admin API. Auth: `Authorization: Bearer <gateway-key>` \
            or `x-api-key: <gateway-key>`. `?token=` query auth is deprecated: it leaks \
            credentials into logs/bookmarks and is disabled in `strict` mode (P2); use \
            header auth. Rotate: `POST /api/admin/auth/rotate` (200 one-time plaintext; \
            401 invalid key; 404 admin-write disabled; 409 open mode has no credential)."
    ),
    modifiers(&SecurityAddon),
    paths(
        handle_admin_overview,
        handle_admin_providers,
        handle_admin_create_provider,
        handle_admin_update_provider,
        handle_admin_delete_provider,
        handle_admin_provider_models,
        handle_admin_models,
        handle_admin_provider_upstream_models,
        handle_admin_create_model,
        handle_admin_update_model,
        handle_admin_delete_model,
        handle_admin_test_model,
        handle_admin_keys,
        handle_admin_create_key,
        handle_admin_update_key,
        handle_admin_delete_key,
        handle_admin_test_key,
        handle_admin_quota,
        handle_admin_quota_benchmark,
        handle_gateway_keys_list,
        handle_gateway_keys_issue,
        handle_gateway_keys_revoke,
        handle_users_list,
        handle_users_create,
        handle_users_get,
        handle_users_update,
        handle_users_delete,
        handle_users_reset_usage,
        handle_admin_get_auto_models,
        handle_admin_put_auto_models,
        handle_admin_get_aggregate_models,
        handle_admin_put_aggregate_models,
        handle_admin_service_status,
        handle_admin_auth_rotate,
        handle_admin_antigravity_auth_url,
        handle_admin_antigravity_pending,
        handle_admin_authorize_antigravity,
        handle_admin_proxy_status
    ),
    components(schemas(
        OverviewView,
        ProviderView,
        CreateProviderPayload,
        UpdateProviderPayload,
        ModelView,
        crate::model_liveness::ModelLivenessStatus,
        crate::model_liveness::ModelLivenessView,
        CreateModelPayload,
        UpdateModelPayload,
        AdminRateLimits,
        UpstreamModelItem,
        UpstreamModelsView,
        KeyView,
        CreateKeyPayload,
        UpdateKeyPayload,
        CreateKeyResponse,
        KeyTestView,
        ModelTestView,
        QuotaKeyView,
        QuotaCycleBenchmarkView,
        QuotaBenchmarkKindView,
        GatewayKeyView,
        IssueGatewayKeyPayload,
        IssueGatewayKeyResponse,
        UserView,
        CreateUserPayload,
        UpdateUserPayload,
        AutoModelsView,
        PutAutoModelsPayload,
        AggregateModelView,
        AggregateModelsView,
        PutAggregateModelsPayload,
        ServiceStatusView,
        RotateView,
        AntigravityAuthUrlView,
        AntigravityPendingView,
        AuthorizeAntigravityPayload,
        AuthorizeAntigravityResponse,
        AntigravityQuotaItemView,
        AntigravityQuotaBucketView,
        AntigravityQuotaGroupView,
        ProxyStatusView
    ))
)]
pub struct AdminApiDoc;

/// P0 OpenAPI auth declaration (contract §4): global HTTP bearer scheme so
/// generated clients send `Authorization: Bearer <gateway-key>`.
pub struct SecurityAddon;

impl utoipa::Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearerAuth",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("ponyllm gateway API key")
                    .build(),
            ),
        );
        openapi.security = Some(vec![utoipa::openapi::security::SecurityRequirement::new(
            "bearerAuth",
            Vec::<String>::new(),
        )]);
    }
}

pub fn admin_routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, patch, post, put};
    axum::Router::new()
        .route("/api/admin/overview", get(handle_admin_overview))
        .route(
            "/api/admin/providers",
            get(handle_admin_providers).post(handle_admin_create_provider),
        )
        .route(
            "/api/admin/providers/{name}",
            put(handle_admin_update_provider).delete(handle_admin_delete_provider),
        )
        .route(
            "/api/admin/providers/{name}/models",
            get(handle_admin_provider_models),
        )
        .route(
            "/api/admin/providers/{name}/upstream-models",
            get(handle_admin_provider_upstream_models),
        )
        .route(
            "/api/admin/models",
            get(handle_admin_models).post(handle_admin_create_model),
        )
        .route(
            "/api/admin/models/{name}",
            put(handle_admin_update_model).delete(handle_admin_delete_model),
        )
        .route(
            "/api/admin/models/{name}/test",
            post(handle_admin_test_model),
        )
        .route(
            "/api/admin/keys",
            get(handle_admin_keys).post(handle_admin_create_key),
        )
        .route(
            "/api/admin/keys/{id}",
            put(handle_admin_update_key).delete(handle_admin_delete_key),
        )
        .route("/api/admin/keys/{id}/test", post(handle_admin_test_key))
        .route("/api/admin/quota", get(handle_admin_quota))
        .route(
            "/api/admin/quota/benchmark",
            get(handle_admin_quota_benchmark),
        )
        .route(
            "/api/admin/auto-models",
            get(handle_admin_get_auto_models).put(handle_admin_put_auto_models),
        )
        .route(
            "/api/admin/aggregate-models",
            get(handle_admin_get_aggregate_models).put(handle_admin_put_aggregate_models),
        )
        .route(
            "/api/admin/service/status",
            get(handle_admin_service_status),
        )
        .route("/api/admin/auth/rotate", post(handle_admin_auth_rotate))
        .route(
            "/api/admin/gateway-keys",
            get(handle_gateway_keys_list).post(handle_gateway_keys_issue),
        )
        .route(
            "/api/admin/gateway-keys/{id}/revoke",
            post(handle_gateway_keys_revoke),
        )
        .route(
            "/api/admin/users",
            get(handle_users_list).post(handle_users_create),
        )
        .route(
            "/api/admin/users/{user_id}",
            get(handle_users_get)
                .put(handle_users_update)
                .delete(handle_users_delete),
        )
        .route(
            "/api/admin/users/{user_id}/reset-usage",
            post(handle_users_reset_usage),
        )
        .route("/api/admin/proxy/status", get(handle_admin_proxy_status))
        .route(
            "/api/admin/oauth/antigravity/auth-url",
            get(handle_admin_antigravity_auth_url),
        )
        .route(
            "/api/admin/oauth/antigravity/pending",
            get(handle_admin_antigravity_pending),
        )
        .route(
            "/api/admin/oauth/antigravity/authorize",
            post(handle_admin_authorize_antigravity),
        )
        .route(
            "/api/admin/plugins",
            get(handle_admin_list_plugins).post(handle_admin_register_plugin),
        )
        .route(
            "/api/admin/plugins/{id}",
            patch(handle_admin_toggle_plugin).delete(handle_admin_delete_plugin),
        )
        .route(
            "/api/admin/plugins/{id}/health",
            post(handle_admin_plugin_health),
        )
        .layer(axum::middleware::from_fn(
            |req, next: axum::middleware::Next| async move {
                let mut res = next.run(req).await;
                let headers = res.headers_mut();
                if !headers.contains_key(axum::http::header::CACHE_CONTROL) {
                    headers.insert(
                        axum::http::header::CACHE_CONTROL,
                        axum::http::HeaderValue::from_static("no-store"),
                    );
                }
                if !headers.contains_key(axum::http::header::PRAGMA) {
                    headers.insert(
                        axum::http::header::PRAGMA,
                        axum::http::HeaderValue::from_static("no-cache"),
                    );
                }
                res
            },
        ))
}

/// Generated OpenAPI document (committed to `web/openapi.json`; regenerated by
/// `cargo test -p ponyllm-server --test admin_contract_tests openapi_dump`).
pub fn openapi_json() -> serde_json::Value {
    serde_json::to_value(<AdminApiDoc as utoipa::OpenApi>::openapi()).expect("openapi serializes")
}

