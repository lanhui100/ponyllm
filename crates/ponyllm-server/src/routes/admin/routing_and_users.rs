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

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AutoModelsView {
    pub auto_models: Vec<String>,
    pub active_models_order: Vec<String>,
    pub config_version: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PutAutoModelsPayload {
    pub auto_models: Vec<String>,
}

#[utoipa::path(get, path = "/api/admin/auto-models", responses((status = 200, body = AutoModelsView)))]
pub async fn handle_admin_get_auto_models(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let auto_models = state.config.read().auto_models.clone();
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp.into_response(),
    };

    // Calculate current effective auto candidates order
    let dummy_req = crate::routes::models::ParsedRequestModel::parse("auto");
    let active_models_order = match state.resolve_routed_targets(&dummy_req, None) {
        Ok(targets) => targets
            .into_iter()
            .map(|t| format!("{}:{}", t.provider_name, t.physical_model))
            .collect(),
        Err(_) => Vec::new(),
    };

    Json(AutoModelsView {
        auto_models,
        active_models_order,
        config_version: file.config_version,
    })
    .into_response()
}

#[utoipa::path(put, path = "/api/admin/auto-models", request_body = PutAutoModelsPayload, responses((status = 200, body = AutoModelsView)))]
pub async fn handle_admin_put_auto_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<PutAutoModelsPayload>,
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

    let cleaned_models: Vec<String> = body
        .auto_models
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    file.gateway.auto_models = cleaned_models.clone();
    let new_version = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.config.write().auto_models = cleaned_models.clone();

    let dummy_req = crate::routes::models::ParsedRequestModel::parse("auto");
    let active_models_order = match state.resolve_routed_targets(&dummy_req, None) {
        Ok(targets) => targets
            .into_iter()
            .map(|t| format!("{}:{}", t.provider_name, t.physical_model))
            .collect(),
        Err(_) => Vec::new(),
    };

    Json(AutoModelsView {
        auto_models: cleaned_models,
        active_models_order,
        config_version: new_version,
    })
    .into_response()
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AggregateModelView {
    /// Client-visible virtual model name (e.g. `deepseek-free`).
    pub name: String,
    /// Ordered `provider/model` priority chain. Declared order IS execution
    /// order; a failed entry cools down for `cooldown_secs` and then re-enters
    /// at the same position (automatic return to the primary).
    pub chain: Vec<String>,
    /// Chain-entry cooldown seconds after a retryable failure (default 90).
    pub cooldown_secs: u64,
}

impl From<&ponyllm_config::AggregateModelSpec> for AggregateModelView {
    fn from(spec: &ponyllm_config::AggregateModelSpec) -> Self {
        Self {
            name: spec.name.clone(),
            chain: spec.chain.clone(),
            cooldown_secs: spec.cooldown_secs,
        }
    }
}

impl From<&AggregateModelView> for ponyllm_config::AggregateModelSpec {
    fn from(view: &AggregateModelView) -> Self {
        Self {
            name: view.name.trim().to_string(),
            chain: view.chain.clone(),
            cooldown_secs: view.cooldown_secs.max(1),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AggregateModelsView {
    pub aggregate_models: Vec<AggregateModelView>,
    pub config_version: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct PutAggregateModelsPayload {
    pub aggregate_models: Vec<AggregateModelView>,
}

/// Reject configurations the router cannot honour, so the console never
/// persists a silently-dead aggregate (empty chain, duplicate name, or a name
/// that shadows a physical model — physical names always win at routing).
pub(super) fn validate_aggregate_models(
    models: &[AggregateModelView],
    config: &crate::config::GatewayConfig,
) -> Result<Vec<ponyllm_config::AggregateModelSpec>, String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<ponyllm_config::AggregateModelSpec> = Vec::with_capacity(models.len());
    for view in models {
        let name = view.name.trim();
        if name.is_empty() {
            return Err("aggregate model name must not be empty".to_string());
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(format!("duplicate aggregate model name '{name}'"));
        }
        let shadows_physical = config.providers.values().any(|p| {
            p.default_model == name || p.models.iter().any(|m| m == name)
        });
        if shadows_physical {
            return Err(format!(
                "aggregate model name '{name}' collides with a configured physical model"
            ));
        }
        let mut chain: Vec<String> = Vec::with_capacity(view.chain.len());
        for entry in &view.chain {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            match entry.split_once('/') {
                Some((p, model)) if !p.trim().is_empty() && !model.trim().is_empty() => {}
                _ => {
                    return Err(format!(
                        "chain entry '{entry}' must be written as 'provider/model'"
                    ))
                }
            }
            chain.push(entry.to_string());
        }
        if chain.is_empty() {
            return Err(format!(
                "aggregate model '{name}' needs at least one chain entry"
            ));
        }
        out.push(ponyllm_config::AggregateModelSpec {
            name: name.to_string(),
            chain,
            cooldown_secs: view.cooldown_secs.max(1),
        });
    }
    Ok(out)
}

#[utoipa::path(get, path = "/api/admin/aggregate-models", responses((status = 200, body = AggregateModelsView)))]
pub async fn handle_admin_get_aggregate_models(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp.into_response(),
    };
    let aggregate_models: Vec<AggregateModelView> = state
        .config
        .read()
        .aggregate_models
        .iter()
        .map(AggregateModelView::from)
        .collect();
    Json(AggregateModelsView {
        aggregate_models,
        config_version: file.config_version,
    })
    .into_response()
}

#[utoipa::path(put, path = "/api/admin/aggregate-models", request_body = PutAggregateModelsPayload, responses((status = 200, body = AggregateModelsView)))]
pub async fn handle_admin_put_aggregate_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<PutAggregateModelsPayload>,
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

    let validated = {
        let cfg = state.config.read();
        match validate_aggregate_models(&body.aggregate_models, &cfg) {
            Ok(v) => v,
            Err(msg) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": msg, "code": "invalid_aggregate_models"}})),
                )
                    .into_response()
            }
        }
    };

    // G4 (contract v3): this is the third independent admin write path, so a
    // wholesale aggregate-chain replacement must not be silent. Capture the
    // pre-write state before the in-memory file is mutated below.
    let version_before = file.config_version;
    let aggregate_count_before = file.gateway.aggregate_models.len();

    file.gateway.aggregate_models = validated.clone();
    let new_version = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.config.write().aggregate_models = validated.clone();

    write_admin_audit(
        &state,
        &headers,
        "aggregate.update",
        "aggregate-models",
        version_before,
        new_version,
        json!({
            "before_count": aggregate_count_before,
            "after_count": validated.len(),
            "names": validated.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    Json(AggregateModelsView {
        aggregate_models: validated.iter().map(AggregateModelView::from).collect(),
        config_version: new_version,
    })
    .into_response()
}

#[utoipa::path(get, path = "/api/admin/service/status", responses((status = 200, body = ServiceStatusView)))]
pub async fn handle_admin_service_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let cfg = state.config.read();
    Json(ServiceStatusView {
        uptime_seconds: Instant::now().duration_since(state.started_at).as_secs(),
        bind: bind_of(&state),
        web_enabled: cfg.web_enabled,
        admin_write_enabled: cfg.admin_write_enabled,
        config_version: file.config_version,
    })
    .into_response()
}

// ---------- gateway credentials (task-27; contract `web-users-api.md`) ----------

/// Render a stored entry as its read-only projection (never leaks salt/hash).
pub(super) fn gateway_key_view(e: &ponyllm_config::GatewayKeyEntry, config_version: u64) -> GatewayKeyView {
    GatewayKeyView {
        id: e.id.clone(),
        scope: e.scope.as_str().to_string(),
        prefix: e.prefix.clone(),
        last4: e.last4.clone(),
        revoked: e.revoked,
        expires_at: e.expires_at,
        config_version,
    }
}

pub(super) fn user_view(e: &ponyllm_config::UserEntry, used_tokens: u64, config_version: u64) -> UserView {
    UserView {
        id: e.id.clone(),
        name: e.name.clone(),
        enabled: e.enabled,
        allowed_models: e.allowed_models.clone(),
        max_tokens: e.max_tokens,
        used_tokens,
        created_at: e.created_at,
        config_version,
    }
}

pub(super) fn parse_gateway_scope(raw: &str) -> Option<KeyScope> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "admin" => Some(KeyScope::Admin),
        "inference" | "infer" => Some(KeyScope::Inference),
        "readonly" | "read" => Some(KeyScope::Readonly),
        _ => None,
    }
}

#[utoipa::path(
    get,
    path = "/api/admin/gateway-keys",
    responses(
        (status = 200, body = [GatewayKeyView]),
        (status = 401, description = "invalid gateway key (current 401 envelope)"),
        (status = 404, description = "admin write channel disabled (`admin_write_disabled`)"),
        (status = 403, description = "insufficient scope (`forbidden`)")
    )
)]
pub async fn handle_gateway_keys_list(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // Read surface shares the admin-write channel gate with `GET /api/admin/keys`.
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let mut views: Vec<GatewayKeyView> = file
        .gateway
        .gateway_keys
        .iter()
        .map(|e| gateway_key_view(e, file.config_version))
        .collect();
    views.sort_by(|a, b| a.id.cmp(&b.id));
    Json(views).into_response()
}

#[utoipa::path(
    post,
    path = "/api/admin/gateway-keys",
    request_body = IssueGatewayKeyPayload,
    responses(
        (status = 201, body = IssueGatewayKeyResponse),
        (status = 400, description = "bad id / scope / expiry"),
        (status = 401, description = "invalid gateway key (current 401 envelope)"),
        (status = 404, description = "admin write channel disabled (`admin_write_disabled`)"),
        (status = 409, description = "key id already exists (`gateway_key_already_exists`)"),
        (status = 412, description = "missing/conflicting If-Match (`precondition_failed`)"),
        (status = 403, description = "insufficient scope (`forbidden`)")
    )
)]
pub async fn handle_gateway_keys_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<IssueGatewayKeyPayload>,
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

    let id = payload.id.trim().to_string();
    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "gateway key id cannot be empty", "code": "invalid_key_id"}})),
        )
            .into_response();
    }
    let Some(scope) = parse_gateway_scope(&payload.scope) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": format!("unknown scope '{}' (admin | inference | readonly)", payload.scope), "code": "invalid_scope"}})),
        )
            .into_response();
    };
    if let Some(exp) = payload.expires_at {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if exp <= now {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": "expires_at must be a future UNIX timestamp", "code": "invalid_expiry"}})),
            )
                .into_response();
        }
    }
    if file.gateway.gateway_keys.iter().any(|k| k.id == id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("gateway key '{id}' already exists"), "code": "gateway_key_already_exists"}})),
        )
            .into_response();
    }

    let (plaintext, mut entry) = ponyllm_config::generate_scoped_gateway_key(&id, scope);
    entry.expires_at = payload.expires_at;
    entry.user_id = payload.user_id;
    file.gateway.gateway_keys.push(entry);

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // Mirror to memory (same-request auth must see the new key; contract
    // requires revoke to sync memory before responding — issuance too).
    if let Some(stored) = file
        .gateway
        .gateway_keys
        .iter()
        .find(|k| k.id == id)
        .cloned()
    {
        let mut cfg = state.config.write();
        if let Some(slot) = cfg.gateway_keys.iter_mut().find(|k| k.id == id) {
            *slot = stored;
        } else {
            cfg.gateway_keys.push(stored);
        }
    }

    tracing::info!(key_id = %id, scope = %scope.as_str(), config_version = new_ver, "admin issued gateway key");
    let mut resp = (
        StatusCode::CREATED,
        Json(IssueGatewayKeyResponse {
            id,
            scope: scope.as_str().to_string(),
            api_key: plaintext,
            expires_at: payload.expires_at,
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

#[utoipa::path(
    post,
    path = "/api/admin/gateway-keys/{id}/revoke",
    params(("id" = String, Path)),
    responses(
        (status = 200, body = GatewayKeyView),
        (status = 401, description = "invalid gateway key (current 401 envelope)"),
        (status = 404, description = "admin write channel disabled (`admin_write_disabled`) or unknown id (`gateway_key_not_found`)"),
        (status = 412, description = "missing/conflicting If-Match (`precondition_failed`)"),
        (status = 403, description = "insufficient scope (`forbidden`)")
    )
)]
/// Hard-delete a gateway credential (2026-09-21 semantic change).
///
/// `revoke` historically flipped `revoked=true` (soft delete); it now REMOVES
/// the entry from disk + memory and keeps NO record of it. A second delete of
/// the same id is therefore 404 (`gateway_key_not_found`), not 200 — there is
/// nothing left to be idempotent over. The deleted id may be re-issued later.
pub async fn handle_gateway_keys_revoke(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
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

    let pos = file.gateway.gateway_keys.iter().position(|k| k.id == id);
    let Some(idx) = pos else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("gateway key '{id}' not found"), "code": "gateway_key_not_found"}})),
        )
            .into_response();
    };
    // Hard delete: remove the entry entirely (disk + memory). No tombstone,
    // no audit row here — the id is immediately free for re-issuance.
    let removed = file.gateway.gateway_keys.remove(idx);

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // Sync memory BEFORE responding: no "disk deleted, memory still allows"
    // window. `authenticate` reads `state.config.gateway_keys`, so the entry
    // must be gone here as well.
    {
        let mut cfg = state.config.write();
        cfg.gateway_keys.retain(|k| k.id != id);
    }

    tracing::info!(key_id = %id, scope = %removed.scope.as_str(), config_version = new_ver, "admin deleted gateway key");
    (StatusCode::OK, Json(gateway_key_view(&removed, new_ver))).into_response()
}

// ===========================================================================
// Users CUD and Quota Administration
// ===========================================================================

#[utoipa::path(
    get,
    path = "/api/admin/users",
    responses((status = 200, body = [UserView]))
)]
pub async fn handle_users_list(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let mut views: Vec<UserView> = file
        .gateway
        .users
        .iter()
        .map(|u| {
            let used = state.user_tracker.get_used_tokens(&u.id);
            user_view(u, used, file.config_version)
        })
        .collect();
    views.sort_by(|a, b| a.id.cmp(&b.id));
    Json(views).into_response()
}

#[utoipa::path(
    post,
    path = "/api/admin/users",
    request_body = CreateUserPayload,
    responses((status = 201, body = UserView))
)]
pub async fn handle_users_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateUserPayload>,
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

    let id = payload.id.trim().to_string();
    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": {"message": "user id cannot be empty", "code": "invalid_user_id"}}),
            ),
        )
            .into_response();
    }
    if file.gateway.users.iter().any(|u| u.id == id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("user '{id}' already exists"), "code": "user_already_exists"}})),
        )
            .into_response();
    }

    let user_entry = ponyllm_config::UserEntry {
        id: id.clone(),
        name: payload.name.trim().to_string(),
        enabled: payload.enabled,
        allowed_models: payload.allowed_models,
        max_tokens: payload.max_tokens,
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        username: None,
        password_hash: None,
        role: ponyllm_config::UserRole::User,
        token_version: 0,
        must_change_password: false,
    };

    file.gateway.users.push(user_entry.clone());
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Mirror to memory
    crate::user_admin::mirror_user_upsert(&state, user_entry.clone());

    tracing::info!(user_id = %id, config_version = new_ver, "admin created user");
    (
        StatusCode::CREATED,
        Json(user_view(&user_entry, 0, new_ver)),
    )
        .into_response()
}

#[utoipa::path(
    get,
    path = "/api/admin/users/{id}",
    params(("id" = String, Path)),
    responses((status = 200, body = UserView))
)]
pub async fn handle_users_get(
    State(state): State<Arc<AppState>>,
    Path(user_id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let Some(user) = file.gateway.users.iter().find(|u| u.id == user_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("user '{user_id}' not found"), "code": "user_not_found"}})),
        )
            .into_response();
    };
    let used = state.user_tracker.get_used_tokens(&user_id);
    (
        StatusCode::OK,
        Json(user_view(user, used, file.config_version)),
    )
        .into_response()
}

#[utoipa::path(
    put,
    path = "/api/admin/users/{id}",
    params(("id" = String, Path)),
    request_body = UpdateUserPayload,
    responses((status = 200, body = UserView))
)]
pub async fn handle_users_update(
    State(state): State<Arc<AppState>>,
    Path(user_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateUserPayload>,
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

    let pos = file.gateway.users.iter().position(|u| u.id == user_id);
    let Some(idx) = pos else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("user '{user_id}' not found"), "code": "user_not_found"}})),
        )
            .into_response();
    };

    let was_enabled = file.gateway.users[idx].enabled;
    let was_enabled_admin = was_enabled && file.gateway.users[idx].role.is_privileged_admin();
    if was_enabled_admin && payload.enabled == Some(false) {
        let enabled_admins = file
            .gateway
            .users
            .iter()
            .filter(|u| u.enabled && u.role.is_privileged_admin())
            .count();
        if enabled_admins <= 1 {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": {"message": "cannot disable the last enabled administrator", "code": "last_admin_protected"}})),
            )
                .into_response();
        }
    }
    if let Some(n) = payload.name {
        file.gateway.users[idx].name = n.trim().to_string();
    }
    if let Some(e) = payload.enabled {
        file.gateway.users[idx].enabled = e;
        if was_enabled && !e {
            file.gateway.users[idx].token_version =
                file.gateway.users[idx].token_version.saturating_add(1);
        }
    }
    if let Some(am) = payload.allowed_models {
        file.gateway.users[idx].allowed_models = Some(am);
    }
    if let Some(mt) = payload.max_tokens {
        file.gateway.users[idx].max_tokens = Some(mt);
    }

    let updated = file.gateway.users[idx].clone();
    let ver_before = file.config_version;
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Mirror to memory
    crate::user_admin::mirror_user_upsert(&state, updated.clone());
    super::write_admin_audit(
        &state,
        &headers,
        "admin.user.update",
        &user_id,
        ver_before,
        new_ver,
        json!({"enabled": updated.enabled, "token_version": updated.token_version}),
    );

    let used = state.user_tracker.get_used_tokens(&user_id);
    (StatusCode::OK, Json(user_view(&updated, used, new_ver))).into_response()
}

#[utoipa::path(
    delete,
    path = "/api/admin/users/{id}",
    params(("id" = String, Path)),
    responses((status = 200, body = UserView))
)]
pub async fn handle_users_delete(
    State(state): State<Arc<AppState>>,
    Path(user_id): Path<String>,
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

    if let Some(target) = file.gateway.users.iter().find(|u| u.id == user_id) {
        if target.enabled && target.role.is_privileged_admin() {
            let enabled_admins = file
                .gateway
                .users
                .iter()
                .filter(|u| u.enabled && u.role.is_privileged_admin())
                .count();
            if enabled_admins <= 1 {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"error": {"message": "cannot delete the last enabled administrator", "code": "last_admin_protected"}})),
                )
                    .into_response();
            }
        }
    }
    let Some((removed, cascade_key_ids)) =
        crate::user_admin::cascade_delete_user_from_config(&mut file, &user_id)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("user '{user_id}' not found"), "code": "user_not_found"}})),
        )
            .into_response();
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    crate::user_admin::mirror_user_delete(&state, &user_id, &cascade_key_ids);

    tracing::info!(user_id = %user_id, cascade_keys = ?cascade_key_ids, config_version = new_ver, "admin deleted user and cascaded keys");
    (StatusCode::OK, Json(user_view(&removed, 0, new_ver))).into_response()
}

#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/reset-usage",
    params(("id" = String, Path)),
    responses((status = 200, body = serde_json::Value))
)]
pub async fn handle_users_reset_usage(
    State(state): State<Arc<AppState>>,
    Path(user_id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let Some(_user) = file.gateway.users.iter().find(|u| u.id == user_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("user '{user_id}' not found"), "code": "user_not_found"}})),
        )
            .into_response();
    };

    crate::user_admin::reset_user_usage(&state, &user_id);
    tracing::info!(user_id = %user_id, "admin reset user usage");
    (
        StatusCode::OK,
        Json(json!({
            "message": "usage reset successfully",
            "user_id": user_id,
            "used_tokens": 0
        })),
    )
        .into_response()
}

#[utoipa::path(
    post,
    path = "/api/admin/auth/rotate",
    responses(
        (status = 200, body = RotateView),
        (status = 401, description = "invalid gateway key (current 401 envelope)"),
        (status = 404, description = "admin write channel disabled (`admin_write_disabled`)"),
        (status = 409, description = "open mode has no credential to rotate (`open_mode_no_credential`)")
    )
)]
pub async fn handle_admin_auth_rotate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    // task-27 human-machine isolation: rotate is admin-only. The `auth`
    // middleware already 403s non-admin scoped keys via the AdminWrite
    // matrix, but this defense-in-depth gate keeps the invariant even if
    // classification is ever bypassed. Legacy bearer maps to admin (dual);
    // open mode has no credential and keeps its 409 below.
    {
        let cfg = state.config.read();
        let strict = matches!(cfg.auth_compat, ponyllm_config::AuthCompat::Strict);
        let entries = cfg.gateway_keys.clone();
        let legacy = cfg.api_key.clone();
        let open = (legacy.trim().is_empty() || legacy.trim().eq_ignore_ascii_case("none"))
            && entries.is_empty();
        if !open {
            match crate::auth::caller_scope(&headers, &entries, &legacy, strict) {
                Some(ponyllm_config::KeyScope::Admin) => {}
                _ => return crate::auth::forbidden("admin-write"),
            }
        }
    }
    if auth_mode(&state) == "open" {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": "开放模式（空 api_key）无凭证可轮转", "code": "open_mode_no_credential"}})),
        )
            .into_response();
    }
    let _lock = state.admin_write_lock.lock().await;
    let (mut file, store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let new_token = ponyllm_config::generate_secure_api_key();
    file.gateway.api_key = new_token.clone();
    let new_version = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.config.write().api_key = new_token.clone();
    tracing::info!(config_version = new_version, "admin rotated gateway token");
    let rotated_at = chrono::Utc::now().to_rfc3339();
    let mut resp = Json(RotateView {
        new_token,
        rotated_at,
        config_version: new_version,
    })
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

