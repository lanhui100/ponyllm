//! Admin API endpoints for managing built-in and external sidecar plugins (`/api/admin/plugins`).

use std::fmt;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use ponyllm_plugin_sdk::{
    redact_url_for_display, PluginError, PluginHealth, PluginHealthStatus,
    PluginRegistrationSummary,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::plugin_host::ExternalPluginAdapter;
use crate::state::AppState;

/// Admin view of a registered plugin including its hotspot-tiered config schema.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminPluginView {
    #[serde(flatten)]
    pub summary: PluginRegistrationSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<PluginHealth>,
}

/// Response body for `GET /api/admin/plugins`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminPluginsListResponse {
    pub plugins: Vec<AdminPluginView>,
}

/// Request body for `POST /api/admin/plugins` (register an external sidecar).
#[derive(Clone, Deserialize, ToSchema)]
pub struct RegisterExternalPluginRequest {
    pub endpoint: String,
    #[serde(default)]
    pub shared_secret: Option<String>,
}

impl fmt::Debug for RegisterExternalPluginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterExternalPluginRequest")
            .field("endpoint", &redact_url_for_display(&self.endpoint))
            .field(
                "shared_secret",
                &self.shared_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Request body for `PATCH /api/admin/plugins/{id}` (enable / disable).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TogglePluginRequest {
    pub enabled: bool,
}

fn admin_error(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        })),
    )
}

fn require_admin_write(state: &AppState) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if !state.config.read().admin_write_enabled {
        return Err(admin_error(
            StatusCode::NOT_FOUND,
            "admin_write_disabled",
            "Admin write endpoints are disabled",
        ));
    }
    Ok(())
}

fn map_plugin_err(err: PluginError) -> (StatusCode, Json<serde_json::Value>) {
    let (status, code) = match &err {
        PluginError::InvalidManifest(_) => (StatusCode::BAD_REQUEST, "invalid_manifest"),
        PluginError::IncompatibleApiVersion { .. } => {
            (StatusCode::BAD_REQUEST, "incompatible_api_version")
        }
        PluginError::NotFound(_) => (StatusCode::NOT_FOUND, "plugin_not_found"),
        PluginError::AlreadyRegistered(_) => (StatusCode::CONFLICT, "plugin_already_registered"),
        PluginError::SecurityRejected(_) => (StatusCode::FORBIDDEN, "plugin_security_rejected"),
        PluginError::Disabled(_) => (StatusCode::BAD_REQUEST, "plugin_disabled"),
        PluginError::Unsupported(_) => (StatusCode::BAD_REQUEST, "plugin_unsupported"),
        PluginError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, "plugin_timeout"),
        PluginError::Transport(_)
        | PluginError::Auth(_)
        | PluginError::Quota(_)
        | PluginError::Internal(_) => (StatusCode::BAD_GATEWAY, "plugin_upstream_error"),
    };
    admin_error(status, code, err.to_string())
}

fn disabled_health() -> PluginHealth {
    PluginHealth {
        status: PluginHealthStatus::Disabled,
        latency_ms: None,
        message: Some("plugin is disabled".into()),
        checked_at: chrono::Utc::now(),
    }
}

/// `GET /api/admin/plugins` — list all built-in and external sidecar plugins.
pub async fn handle_admin_list_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let summaries = state.plugin_registry.list_summaries();
    let plugins = summaries
        .into_iter()
        .map(|summary| {
            let health = (!summary.enabled).then(disabled_health);
            AdminPluginView { summary, health }
        })
        .collect();
    Json(AdminPluginsListResponse { plugins })
}

/// `POST /api/admin/plugins` — connect, validate, and register an external sidecar plugin.
pub async fn handle_admin_register_plugin(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RegisterExternalPluginRequest>,
) -> impl IntoResponse {
    if let Err(resp) = require_admin_write(&state) {
        return resp.into_response();
    }

    // Perform outbound sidecar network I/O BEFORE acquiring the global admin_write_lock
    // so a slow/unreachable sidecar never stalls unrelated admin writes.
    let adapter = match ExternalPluginAdapter::connect(&req.endpoint, req.shared_secret).await {
        Ok(a) => a,
        Err(e) => return map_plugin_err(e).into_response(),
    };
    let endpoint_redacted = adapter.redacted_endpoint();
    let plugin_id = ponyllm_plugin_sdk::ProviderPlugin::manifest(&adapter)
        .id
        .clone();
    let health = ponyllm_plugin_sdk::ProviderPlugin::health(&adapter).await;

    let _guard = state.admin_write_lock.lock().await;
    if let Err(e) = state
        .plugin_registry
        .upsert_external(Arc::new(adapter), endpoint_redacted)
    {
        return map_plugin_err(e).into_response();
    }

    let Some(summary) = state
        .plugin_registry
        .list_summaries()
        .into_iter()
        .find(|s| s.manifest.id == plugin_id)
    else {
        return admin_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin_registry_inconsistent",
            "registered plugin disappeared from registry",
        )
        .into_response();
    };

    (
        StatusCode::CREATED,
        Json(AdminPluginView {
            summary,
            health: Some(health),
        }),
    )
        .into_response()
}

/// `PATCH /api/admin/plugins/{id}` — enable or disable a registered plugin.
pub async fn handle_admin_toggle_plugin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<TogglePluginRequest>,
) -> impl IntoResponse {
    if let Err(resp) = require_admin_write(&state) {
        return resp.into_response();
    }
    let _guard = state.admin_write_lock.lock().await;
    if let Err(e) = state.plugin_registry.set_enabled(&id, req.enabled) {
        return map_plugin_err(e).into_response();
    }
    let Some(summary) = state
        .plugin_registry
        .list_summaries()
        .into_iter()
        .find(|s| s.manifest.id == id)
    else {
        return admin_error(
            StatusCode::NOT_FOUND,
            "plugin_not_found",
            format!("plugin '{id}' not found"),
        )
        .into_response();
    };
    let health = (!summary.enabled).then(disabled_health);
    (StatusCode::OK, Json(AdminPluginView { summary, health })).into_response()
}

/// `DELETE /api/admin/plugins/{id}` — unregister an external sidecar plugin.
pub async fn handle_admin_delete_plugin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = require_admin_write(&state) {
        return resp.into_response();
    }
    let _guard = state.admin_write_lock.lock().await;
    match state.plugin_registry.unregister_external(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_plugin_err(e).into_response(),
    }
}

/// `POST /api/admin/plugins/{id}/health` — run a live health check on a plugin.
pub async fn handle_admin_plugin_health(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = require_admin_write(&state) {
        return resp.into_response();
    }
    let Some((plugin, enabled)) = state.plugin_registry.get_any(&id) else {
        return admin_error(
            StatusCode::NOT_FOUND,
            "plugin_not_found",
            format!("plugin '{id}' not found"),
        )
        .into_response();
    };
    if !enabled {
        return (StatusCode::OK, Json(disabled_health())).into_response();
    }
    let health = plugin.health().await;
    (StatusCode::OK, Json(health)).into_response()
}
