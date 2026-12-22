//! Browser-confirmed authorization link flow for external Skills.
//!
//! Lifecycle:
//! 1. Skill calls `POST /api/skill-auth/sessions` with `skill_name`, `scopes`,
//!    and optional `ttl_secs`. Server creates a bounded in-memory pending
//!    session (10-min TTL, max 8 pending per IP, max 256 global) and returns
//!    `session_id`, `auth_path`, and a high-entropy `poll_secret` (returned
//!    only to the caller).
//! 2. User opens `<GW>/skill-auth?session=<session_id>` in a browser.
//!    Web Console authenticates the user and calls `GET /api/skill-auth/sessions/{id}`
//!    to display the requested capabilities, then `POST .../approve` or `.../deny`.
//!    Only privileged admins (`Permission::RoleManage` via JWT, `KeyScope::Admin`
//!    session cookie with CSRF header, or non-skill-scoped `KeyScope::Admin`
//!    Bearer key) inside `admin_allowed_ips` may inspect, approve, or deny.
//!    Skill-scoped keys are unconditionally rejected.
//! 3. Skill polls `POST /api/skill-auth/sessions/{id}/poll` with `poll_secret`.
//!    Upon approval, the issued revocable `GatewayKeyEntry` plaintext is
//!    delivered exactly once (`Cache-Control: no-store`) and wiped from memory.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ponyllm_config::{AuthCompat, AuthMode, KeyScope};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::{constant_time_eq, validate_skill_scopes, AuthVerdict};
use crate::routes::admin::{check_admin_write_enabled, load_store_config, save_store_config};
use crate::state::AppState;

const SKILL_AUTH_SESSION_TTL_SECS: i64 = 600;
const MAX_PENDING_SKILL_AUTH_SESSIONS: usize = 256;
const MAX_PENDING_PER_IP: usize = 8;
const MIN_TOKEN_TTL_SECS: u64 = 300;
const DEFAULT_TOKEN_TTL_SECS: u64 = 7 * 24 * 3600;
const MAX_TOKEN_TTL_SECS: u64 = 30 * 24 * 3600;
const CSRF_CONSOLE_HEADER: &str = "x-requested-with";
const CSRF_CONSOLE_VALUE: &str = "ponyllm-console";

#[derive(Debug, Deserialize)]
pub struct StartSkillAuthPayload {
    pub skill_name: String,
    pub scopes: Vec<String>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Serialize)]
pub struct StartSkillAuthResponse {
    pub session_id: String,
    pub poll_secret: String,
    pub auth_path: String,
    pub skill_name: String,
    pub scopes: Vec<String>,
    pub ttl_secs: u64,
    pub expires_in: i64,
    pub expires_at: i64,
}

impl std::fmt::Debug for StartSkillAuthResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartSkillAuthResponse")
            .field("session_id", &self.session_id)
            .field("poll_secret", &"[REDACTED]")
            .field("auth_path", &self.auth_path)
            .field("skill_name", &self.skill_name)
            .field("scopes", &self.scopes)
            .field("ttl_secs", &self.ttl_secs)
            .field("expires_in", &self.expires_in)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Serialize)]
pub struct SkillAuthSessionView {
    pub session_id: String,
    pub skill_name: String,
    pub requested_scopes: Vec<String>,
    pub approved_scopes: Vec<String>,
    pub ttl_secs: u64,
    pub status: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub issued_key_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ApproveSkillAuthPayload {
    /// Optional subset of `requested_scopes` approved by the admin.
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    /// Optional override for token TTL (bounded by `MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS`).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct PollSkillAuthPayload {
    pub poll_secret: String,
}

struct PrivilegedAdmin {
    user_id: Option<String>,
    actor: String,
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn resolve_ip(
    headers: &HeaderMap,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    state: &AppState,
) -> IpAddr {
    let remote_peer = peer
        .map(|c| c.0 .0.ip())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let trusted = state.trusted_proxies.read().clone();
    crate::auth::resolve_client_ip(
        headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()),
        headers.get("x-real-ip").and_then(|v| v.to_str().ok()),
        remote_peer,
        &trusted,
    )
}

/// Admin IP allowlist fence — identical fail-closed semantics to `app.rs` & `session.rs`.
fn admin_fence_denies(client_ip: IpAddr, state: &AppState) -> bool {
    let fence = state.admin_ip_allowlist.read();
    if let Some(ref nets) = *fence {
        if !nets.is_empty() && !nets.iter().any(|n| n.contains(&client_ip)) {
            return true;
        }
    }
    false
}

fn sanitize_skill_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("skill_name must be 1..=64 characters".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
    {
        return Err(
            "skill_name may only contain ASCII letters, digits, '-', '_', '.', and spaces"
                .to_string(),
        );
    }
    Ok(trimmed.to_string())
}

fn slugify_skill_name(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    let capped: String = trimmed.chars().take(24).collect();
    if capped.is_empty() {
        "skill".to_string()
    } else {
        capped
    }
}

fn no_store_response(status: StatusCode, body: serde_json::Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim())
        .and_then(|s| {
            if s.len() > 7 && s[..7].eq_ignore_ascii_case("bearer ") {
                let t = s[7..].trim();
                if !t.is_empty() {
                    return Some(t);
                }
            }
            None
        })
}

fn has_console_csrf_header(headers: &HeaderMap) -> bool {
    headers
        .get(CSRF_CONSOLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(CSRF_CONSOLE_VALUE))
}

/// Authenticate a privileged human admin (or non-skill-scoped Admin key) for
/// viewing, approving, or denying skill authorization sessions.
///
/// Precedence (explicit credentials override stale cookies):
/// 1. `Authorization: Bearer <token>` (JWT with `Permission::RoleManage`, or
///    non-skill-scoped `KeyScope::Admin` gateway key).
/// 2. `ponyllm_session` cookie (requires `KeyScope::Admin`; on non-safe methods
///    requires `X-Pony-Session` double-submit CSRF header matching `sid`).
/// 3. `ponyllm_jwt` HttpOnly cookie (on safe GET always allowed; on state-changing
///    POST requires explicit `X-Requested-With: ponyllm-console` CSRF header).
///
/// Unconditionally rejects `user`, `auditor`, `operator`, `must_change_password`
/// users, and any gateway key with `skill_scopes.is_some()`.
fn authenticate_privileged_admin(
    state: &AppState,
    headers: &HeaderMap,
    client_ip: IpAddr,
    is_safe_method: bool,
) -> Result<PrivilegedAdmin, Response> {
    let (auth_mode, entries, legacy_key, compat) = {
        let cfg = state.config.read();
        (
            cfg.auth_mode,
            cfg.gateway_keys.clone(),
            cfg.api_key.clone(),
            cfg.auth_compat,
        )
    };

    // Explicit open mode allows local/dev administration without credentials.
    if matches!(auth_mode, AuthMode::Open)
        && legacy_key.trim().is_empty()
        && entries.is_empty()
        && !state.user_plane_enabled
    {
        return Ok(PrivilegedAdmin {
            user_id: None,
            actor: "open-mode".to_string(),
        });
    }

    // 1. Check Authorization: Bearer <token> first (JWT, then non-skill Admin key).
    if let Some(token) = extract_bearer_token(headers) {
        if let Some(secret) = state.jwt_secret.clone() {
            if let Ok(claims) = crate::auth::verify_user_jwt(
                token,
                &secret,
                state.jwt_issuer,
                &state.user_tracker,
            ) {
                if state
                    .user_tracker
                    .get_user(&claims.sub)
                    .is_some_and(|u| u.must_change_password)
                {
                    return Err(crate::auth::password_change_required());
                }
                let parsed_role = ponyllm_core::UserRole::parse_wire(&claims.role)
                    .unwrap_or(ponyllm_core::UserRole::User);
                if ponyllm_core::role_has_permission(
                    parsed_role,
                    ponyllm_core::Permission::RoleManage,
                ) {
                    return Ok(PrivilegedAdmin {
                        user_id: Some(claims.sub.clone()),
                        actor: format!("user:{}", claims.sub),
                    });
                }
                return Err(crate::auth::forbidden("skill-auth-admin"));
            }
        }

        let strict = matches!(compat, AuthCompat::Strict);
        let prefix = crate::auth::ratelimit_prefix(Some(token));
        if state.auth_ratelimiter.check(client_ip, prefix).is_err() {
            return Err(crate::auth::rate_limited());
        }
        match crate::auth::authenticate(token, &entries, &legacy_key, strict) {
            AuthVerdict::Allowed {
                scope,
                key_id,
                user_id,
                skill_scopes,
            } => {
                if skill_scopes.is_some() || scope != KeyScope::Admin {
                    return Err(crate::auth::forbidden("skill-auth-admin"));
                }
                state.auth_ratelimiter.clear_failures(client_ip, prefix);
                let actor = key_id
                    .as_deref()
                    .map(|k| format!("key:{k}"))
                    .unwrap_or_else(|| "legacy-admin".to_string());
                return Ok(PrivilegedAdmin { user_id, actor });
            }
            AuthVerdict::LegacyDisabled => {
                state.auth_ratelimiter.record_failure(client_ip, prefix);
                return Err(crate::auth::legacy_disabled());
            }
            AuthVerdict::Invalid => {
                state.auth_ratelimiter.record_failure(client_ip, prefix);
                return Err(crate::auth::invalid_api_key());
            }
        }
    }

    // 2. Check HttpOnly admin session cookie (with mandatory X-Pony-Session CSRF check on POST).
    if let Some(sid) = crate::routes::session::session_cookie_sid(headers) {
        if let Some(store) = state.admin_session_store.read().clone() {
            if let Some(scope) = store.validate(&sid) {
                if !is_safe_method {
                    let hdr_sid = headers
                        .get("x-pony-session")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.trim());
                    let csrf_ok = hdr_sid
                        .map(|h| crate::auth::sids_equal(h, &sid))
                        .unwrap_or(false);
                    if !csrf_ok {
                        return Err(crate::auth::csrf_forbidden());
                    }
                }
                if scope == KeyScope::Admin {
                    return Ok(PrivilegedAdmin {
                        user_id: None,
                        actor: "admin-session".to_string(),
                    });
                }
                return Err(crate::auth::forbidden("skill-auth-admin"));
            }
        }
    }

    // 3. Check HttpOnly `ponyllm_jwt` cookie (on POST requires X-Requested-With CSRF header).
    if state.user_plane_enabled {
        if let Some(cookie_jwt) = crate::routes::user::extract_user_jwt_from_cookie(headers) {
            if !is_safe_method && !has_console_csrf_header(headers) {
                return Err(crate::auth::csrf_forbidden());
            }
            if state.auth_ratelimiter.check(client_ip, "jwt-cookie").is_err() {
                return Err(crate::auth::rate_limited());
            }
            let Some(secret) = state.jwt_secret.clone() else {
                return Err(crate::auth::unauthorized("JWT verification unavailable"));
            };
            match crate::auth::verify_user_jwt(
                &cookie_jwt,
                &secret,
                state.jwt_issuer,
                &state.user_tracker,
            ) {
                Ok(claims) => {
                    if state
                        .user_tracker
                        .get_user(&claims.sub)
                        .is_some_and(|u| u.must_change_password)
                    {
                        return Err(crate::auth::password_change_required());
                    }
                    let parsed_role = ponyllm_core::UserRole::parse_wire(&claims.role)
                        .unwrap_or(ponyllm_core::UserRole::User);
                    if ponyllm_core::role_has_permission(
                        parsed_role,
                        ponyllm_core::Permission::RoleManage,
                    ) {
                        return Ok(PrivilegedAdmin {
                            user_id: Some(claims.sub.clone()),
                            actor: format!("user:{}", claims.sub),
                        });
                    }
                    return Err(crate::auth::forbidden("skill-auth-admin"));
                }
                Err(_) => {
                    state
                        .auth_ratelimiter
                        .record_failure(client_ip, "jwt-cookie");
                    return Err(crate::auth::unauthorized("invalid or expired session token"));
                }
            }
        }
    }

    Err(crate::auth::unauthorized(
        "Privileged admin authentication required",
    ))
}

/// `POST /api/skill-auth/sessions` — initiate a browser-confirmed skill authorization session.
pub async fn handle_skill_auth_start(
    State(state): State<Arc<AppState>>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(payload): Json<StartSkillAuthPayload>,
) -> impl IntoResponse {
    let client_ip = resolve_ip(&headers, peer, &state);
    if state
        .auth_ratelimiter
        .check(client_ip, "skill-auth-start")
        .is_err()
    {
        return crate::auth::rate_limited();
    }

    let skill_name = match sanitize_skill_name(&payload.skill_name) {
        Ok(n) => n,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_skill_name"}})),
            )
                .into_response();
        }
    };

    let scopes = match validate_skill_scopes(&payload.scopes) {
        Ok(s) => s,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_skill_scopes"}})),
            )
                .into_response();
        }
    };

    let ttl_secs = payload.ttl_secs.unwrap_or(DEFAULT_TOKEN_TTL_SECS);
    if !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl_secs) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "message": format!(
                        "ttl_secs must be between {} and {} seconds",
                        MIN_TOKEN_TTL_SECS, MAX_TOKEN_TTL_SECS
                    ),
                    "code": "invalid_ttl"
                }
            })),
        )
            .into_response();
    }

    let now = now_unix();
    let expires_at = now + SKILL_AUTH_SESSION_TTL_SECS;
    let session_id = uuid::Uuid::new_v4().simple().to_string();
    let poll_secret = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    {
        let mut map = state.pending_skill_auth.write();
        map.retain(|_, s| s.expires_at_unix > now && s.status != SkillAuthStatus::Claimed);

        let per_ip_count = map
            .values()
            .filter(|s| s.created_by_ip == client_ip && s.status == SkillAuthStatus::Pending)
            .count();
        if per_ip_count >= MAX_PENDING_PER_IP || map.len() >= MAX_PENDING_SKILL_AUTH_SESSIONS {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {
                        "message": "too many pending skill authorization sessions; try again later",
                        "code": "too_many_pending_sessions"
                    }
                })),
            )
                .into_response();
        }

        map.insert(
            session_id.clone(),
            PendingSkillAuthSession {
                session_id: session_id.clone(),
                skill_name: skill_name.clone(),
                requested_scopes: scopes.clone(),
                approved_scopes: Vec::new(),
                ttl_secs,
                poll_secret: poll_secret.clone(),
                status: SkillAuthStatus::Pending,
                created_by_ip: client_ip,
                created_at_unix: now,
                expires_at_unix: expires_at,
                issued_key_id: None,
                issued_api_key: None,
                issued_key_expires_at: None,
                approved_by: None,
            },
        );
    }

    let auth_path = format!("/skill-auth?session={}", session_id);
    tracing::info!(
        session_id = %session_id,
        skill_name = %skill_name,
        scopes = ?scopes,
        client_ip = %client_ip,
        "skill authorization session started"
    );

    no_store_response(
        StatusCode::CREATED,
        serde_json::to_value(StartSkillAuthResponse {
            session_id,
            poll_secret,
            auth_path,
            skill_name,
            scopes,
            ttl_secs,
            expires_in: SKILL_AUTH_SESSION_TTL_SECS,
            expires_at,
        })
        .unwrap_or_else(|_| json!({})),
    )
}

/// `GET /api/skill-auth/sessions/{id}` — inspect a pending session for the Web Consent UI.
pub async fn handle_skill_auth_get(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let client_ip = resolve_ip(&headers, peer, &state);
    if admin_fence_denies(client_ip, &state) {
        return crate::app::admin_fence_denied();
    }
    if let Err(resp) = authenticate_privileged_admin(&state, &headers, client_ip, true) {
        return resp;
    }

    let now = now_unix();
    let map = state.pending_skill_auth.read();
    let Some(s) = map.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": "authorization session not found", "code": "session_not_found"}})),
        )
            .into_response();
    };

    let status = if now > s.expires_at_unix && s.status == SkillAuthStatus::Pending {
        "expired".to_string()
    } else {
        s.status.as_str().to_string()
    };

    no_store_response(
        StatusCode::OK,
        serde_json::to_value(SkillAuthSessionView {
            session_id: s.session_id.clone(),
            skill_name: s.skill_name.clone(),
            requested_scopes: s.requested_scopes.clone(),
            approved_scopes: s.approved_scopes.clone(),
            ttl_secs: s.ttl_secs,
            status,
            created_at: s.created_at_unix,
            expires_at: s.expires_at_unix,
            issued_key_id: s.issued_key_id.clone(),
        })
        .unwrap_or_else(|_| json!({})),
    )
}

/// `POST /api/skill-auth/sessions/{id}/approve` — approve a pending session and issue a scoped key.
pub async fn handle_skill_auth_approve(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    payload: Option<Json<ApproveSkillAuthPayload>>,
) -> impl IntoResponse {
    let client_ip = resolve_ip(&headers, peer, &state);
    if admin_fence_denies(client_ip, &state) {
        return crate::app::admin_fence_denied();
    }
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let admin = match authenticate_privileged_admin(&state, &headers, client_ip, false) {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let body = payload.map(|Json(p)| p).unwrap_or_default();
    let _lock = state.admin_write_lock.lock().await;
    let now = now_unix();

    let (skill_name, approved_scopes, ttl_secs) = {
        let map = state.pending_skill_auth.read();
        let Some(s) = map.get(&id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": "authorization session not found", "code": "session_not_found"}})),
            )
                .into_response();
        };
        if now > s.expires_at_unix {
            return (
                StatusCode::GONE,
                Json(json!({"error": {"message": "authorization session expired", "code": "session_expired"}})),
            )
                .into_response();
        }
        if s.status != SkillAuthStatus::Pending {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": {"message": format!("session is already {}", s.status.as_str()), "code": "session_not_pending"}})),
            )
                .into_response();
        }

        let approved_scopes = match body.scopes {
            Some(ref custom) => match validate_skill_scopes(custom) {
                Ok(valid) => {
                    if !valid.iter().all(|sc| s.requested_scopes.contains(sc)) {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "approved scopes must be a subset of requested scopes", "code": "scope_escalation_rejected"}})),
                        )
                            .into_response();
                    }
                    valid
                }
                Err(msg) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"message": msg, "code": "invalid_skill_scopes"}})),
                    )
                        .into_response();
                }
            },
            None => s.requested_scopes.clone(),
        };

        let ttl_secs = body.ttl_secs.unwrap_or(s.ttl_secs);
        if !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&ttl_secs) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": "invalid ttl_secs", "code": "invalid_ttl"}})),
            )
                .into_response();
        }

        (s.skill_name.clone(), approved_scopes, ttl_secs)
    };

    let (mut file, store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };

    let short_rand = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let key_id = format!("skill-{}-{}", slugify_skill_name(&skill_name), short_rand);
    let key_expires_at = now + ttl_secs as i64;

    let (plaintext, mut entry) =
        ponyllm_config::generate_scoped_gateway_key(&key_id, KeyScope::Admin);
    entry.expires_at = Some(key_expires_at);
    entry.name = Some(format!("Skill: {}", skill_name));
    entry.user_id = admin.user_id.clone();
    entry.created_by = admin.user_id.clone();
    entry.skill_scopes = Some(approved_scopes.clone());
    file.gateway.gateway_keys.push(entry.clone());

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Mirror to memory immediately so the newly issued key works on the next request.
    {
        let mut cfg = state.config.write();
        cfg.gateway_keys.push(entry);
    }

    // Re-check status under write lock (serialized with deny via admin_write_lock).
    {
        let mut map = state.pending_skill_auth.write();
        let Some(s) = map.get_mut(&id) else {
            return (
                StatusCode::GONE,
                Json(json!({"error": {"message": "authorization session expired", "code": "session_expired"}})),
            )
                .into_response();
        };
        if s.status != SkillAuthStatus::Pending {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": {"message": format!("session is already {}", s.status.as_str()), "code": "session_not_pending"}})),
            )
                .into_response();
        }
        s.status = SkillAuthStatus::Approved;
        s.approved_scopes = approved_scopes.clone();
        s.issued_key_id = Some(key_id.clone());
        s.issued_api_key = Some(plaintext);
        s.issued_key_expires_at = Some(key_expires_at);
        s.approved_by = Some(admin.actor.clone());
    }

    tracing::info!(
        session_id = %id,
        key_id = %key_id,
        skill_name = %skill_name,
        scopes = ?approved_scopes,
        actor = %admin.actor,
        config_version = new_ver,
        "skill authorization approved and scoped gateway key issued"
    );

    no_store_response(
        StatusCode::OK,
        json!({
            "session_id": id,
            "status": "approved",
            "key_id": key_id,
            "scopes": approved_scopes,
            "expires_at": key_expires_at,
            "config_version": new_ver,
        }),
    )
}

/// `POST /api/skill-auth/sessions/{id}/deny` — deny a pending session.
pub async fn handle_skill_auth_deny(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let client_ip = resolve_ip(&headers, peer, &state);
    if admin_fence_denies(client_ip, &state) {
        return crate::app::admin_fence_denied();
    }
    let admin = match authenticate_privileged_admin(&state, &headers, client_ip, false) {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    // Serialize with handle_skill_auth_approve to prevent approve/deny TOCTOU race.
    let _lock = state.admin_write_lock.lock().await;
    let now = now_unix();
    let mut map = state.pending_skill_auth.write();
    let Some(s) = map.get_mut(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": "authorization session not found", "code": "session_not_found"}})),
        )
            .into_response();
    };
    if now > s.expires_at_unix {
        return (
            StatusCode::GONE,
            Json(json!({"error": {"message": "authorization session expired", "code": "session_expired"}})),
        )
            .into_response();
    }
    if s.status != SkillAuthStatus::Pending {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("session is already {}", s.status.as_str()), "code": "session_not_pending"}})),
        )
            .into_response();
    }

    s.status = SkillAuthStatus::Denied;
    s.issued_api_key = None;
    tracing::info!(
        session_id = %id,
        skill_name = %s.skill_name,
        actor = %admin.actor,
        "skill authorization denied"
    );

    no_store_response(
        StatusCode::OK,
        json!({
            "session_id": id,
            "status": "denied",
        }),
    )
}

/// `POST /api/skill-auth/sessions/{id}/poll` — poll session status and claim the key once.
pub async fn handle_skill_auth_poll(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(payload): Json<PollSkillAuthPayload>,
) -> impl IntoResponse {
    let client_ip = resolve_ip(&headers, peer, &state);
    if state
        .auth_ratelimiter
        .check(client_ip, "skill-auth-poll")
        .is_err()
    {
        return crate::auth::rate_limited();
    }

    let now = now_unix();
    let mut map = state.pending_skill_auth.write();
    let Some(s) = map.get_mut(&id) else {
        state
            .auth_ratelimiter
            .record_failure(client_ip, "skill-auth-poll");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "invalid session or poll secret", "code": "invalid_poll_secret"}})),
        )
            .into_response();
    };

    if !constant_time_eq(payload.poll_secret.as_bytes(), s.poll_secret.as_bytes()) {
        state
            .auth_ratelimiter
            .record_failure(client_ip, "skill-auth-poll");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "invalid session or poll secret", "code": "invalid_poll_secret"}})),
        )
            .into_response();
    }

    if now > s.expires_at_unix {
        map.remove(&id);
        return (
            StatusCode::GONE,
            Json(json!({"error": {"message": "authorization session expired", "code": "session_expired"}})),
        )
            .into_response();
    }

    match s.status {
        SkillAuthStatus::Pending => no_store_response(
            StatusCode::OK,
            json!({
                "status": "pending",
                "expires_at": s.expires_at_unix,
            }),
        ),
        SkillAuthStatus::Denied => no_store_response(
            StatusCode::OK,
            json!({
                "status": "denied",
            }),
        ),
        SkillAuthStatus::Claimed => (
            StatusCode::GONE,
            Json(json!({"error": {"message": "authorization token already claimed", "code": "already_claimed"}})),
        )
            .into_response(),
        SkillAuthStatus::Approved => {
            let api_key = s.issued_api_key.take();
            let key_id = s.issued_key_id.clone();
            let scopes = s.approved_scopes.clone();
            let expires_at = s.issued_key_expires_at;
            s.status = SkillAuthStatus::Claimed;

            let Some(api_key) = api_key else {
                return (
                    StatusCode::GONE,
                    Json(json!({"error": {"message": "authorization token already claimed", "code": "already_claimed"}})),
                )
                    .into_response();
            };

            no_store_response(
                StatusCode::OK,
                json!({
                    "status": "approved",
                    "api_key": api_key,
                    "key_id": key_id,
                    "scopes": scopes,
                    "expires_at": expires_at,
                }),
            )
        }
    }
}

pub fn skill_auth_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/skill-auth/sessions", post(handle_skill_auth_start))
        .route("/api/skill-auth/sessions/{id}", get(handle_skill_auth_get))
        .route(
            "/api/skill-auth/sessions/{id}/approve",
            post(handle_skill_auth_approve),
        )
        .route(
            "/api/skill-auth/sessions/{id}/deny",
            post(handle_skill_auth_deny),
        )
        .route(
            "/api/skill-auth/sessions/{id}/poll",
            post(handle_skill_auth_poll),
        )
}

/// Lifecycle state of a browser-confirmed skill authorization session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillAuthStatus {
    Pending,
    Approved,
    Denied,
    Claimed,
}

impl SkillAuthStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Claimed => "claimed",
        }
    }
}

/// In-memory pending skill authorization session (10-minute TTL, one-time token pickup).
pub struct PendingSkillAuthSession {
    pub session_id: String,
    pub skill_name: String,
    pub requested_scopes: Vec<String>,
    pub approved_scopes: Vec<String>,
    pub ttl_secs: u64,
    pub poll_secret: String,
    pub status: SkillAuthStatus,
    pub created_by_ip: std::net::IpAddr,
    pub created_at_unix: i64,
    pub expires_at_unix: i64,
    pub issued_key_id: Option<String>,
    pub issued_api_key: Option<String>,
    pub issued_key_expires_at: Option<i64>,
    pub approved_by: Option<String>,
}

impl std::fmt::Debug for PendingSkillAuthSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingSkillAuthSession")
            .field("session_id", &self.session_id)
            .field("skill_name", &self.skill_name)
            .field("requested_scopes", &self.requested_scopes)
            .field("status", &self.status)
            .field("expires_at_unix", &self.expires_at_unix)
            .field("issued_key_id", &self.issued_key_id)
            .finish()
    }
}
