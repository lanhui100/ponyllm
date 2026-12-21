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

pub(super) fn uuid_simple() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(super) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

pub(super) fn escape_json_for_html_script(s: &str) -> String {
    s.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

pub(super) fn render_oauth_callback_html(
    success: bool,
    code: Option<&str>,
    state: Option<&str>,
    error: Option<&str>,
    target_origin: Option<&str>,
) -> String {
    let title = if success {
        "Google 授权成功"
    } else {
        "Google 授权失败"
    };
    let status_icon = if success {
        r##"<div style="width:52px;height:52px;border-radius:50%;background:#059669;display:flex;align-items:center;justify-content:center;margin:0 auto 16px;box-shadow:0 0 20px rgba(16,185,129,0.35);"><svg width="26" height="26" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"></polyline></svg></div>"##
    } else {
        r##"<div style="width:52px;height:52px;border-radius:50%;background:#dc2626;display:flex;align-items:center;justify-content:center;margin:0 auto 16px;box-shadow:0 0 20px rgba(239,68,68,0.35);"><svg width="26" height="26" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"></line><line x1="6" y1="6" x2="18" y2="18"></line></svg></div>"##
    };
    let main_heading = if success {
        "授权已成功完成"
    } else {
        "授权未能完成"
    };
    let raw_desc = if success {
        "已接收到 Google 授权凭据，正在通知 PonyLLM Web 控制台自动闭环..."
    } else {
        error.unwrap_or("未能从 Google 回调中获取到有效的授权凭据")
    };
    let sub_desc = escape_html(raw_desc);

    let js_code = escape_json_for_html_script(
        &serde_json::to_string(&code.unwrap_or("")).unwrap_or_default(),
    );
    let js_state = escape_json_for_html_script(
        &serde_json::to_string(&state.unwrap_or("")).unwrap_or_default(),
    );
    let js_error = escape_json_for_html_script(
        &serde_json::to_string(&error.unwrap_or("")).unwrap_or_default(),
    );
    let js_success = if success { "true" } else { "false" };
    let js_target_origin = match target_origin {
        Some(o) if !o.trim().is_empty() => {
            serde_json::to_string(o).unwrap_or_else(|_| "window.location.origin".to_string())
        }
        _ => "window.location.origin".to_string(),
    };

    format!(
        r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width,initial-scale=1">
    <title>{title} - PonyLLM</title>
    <style>
        body {{
            background: #09090b;
            color: #f4f4f5;
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
            display: flex;
            align-items: center;
            justify-content: center;
            min-height: 100vh;
            margin: 0;
            padding: 24px;
            box-sizing: border-box;
        }}
        .card {{
            background: #18181b;
            border: 1px solid #27272a;
            border-radius: 12px;
            padding: 36px 28px;
            max-width: 440px;
            width: 100%;
            text-align: center;
            box-shadow: 0 20px 25px -5px rgba(0, 0, 0, 0.5), 0 8px 10px -6px rgba(0, 0, 0, 0.5);
        }}
        h2 {{ margin: 0 0 10px; font-size: 20px; font-weight: 600; }}
        p {{ margin: 0 0 20px; color: #a1a1aa; font-size: 14px; line-height: 1.5; word-break: break-word; }}
        .tip {{ font-size: 12px; color: #71717a; border-top: 1px solid #27272a; padding-top: 16px; margin: 0; }}
    </style>
</head>
<body>
    <div class="card">
        {status_icon}
        <h2>{main_heading}</h2>
        <p>{sub_desc}</p>
        <p class="tip" id="closeTip">本窗口将在 1.5 秒后自动关闭。若未关闭，可直接手动关闭本标签页。</p>
    </div>
    <script>
        (function() {{
            var payload = {{
                type: 'antigravity:oauth_callback',
                success: {js_success},
                code: {js_code},
                state: {js_state},
                error: {js_error}
            }};
            var targetOrigin = {js_target_origin};
            if (window.opener) {{
                try {{
                    window.opener.postMessage(payload, targetOrigin);
                }} catch (e) {{}}
                setTimeout(function() {{
                    window.close();
                }}, 1500);
            }} else {{
                var tip = document.getElementById('closeTip');
                if (tip) {{
                    tip.innerText = '您可以直接关闭此标签页并返回 PonyLLM 控制台。';
                }}
            }}
        }})();
    </script>
</body>
</html>"##
    )
}

/// Public OAuth2 callback endpoint (`GET /oauth2callback`), exempt from auth.
/// Receives authorization code from Google, records it into in-memory pending state,
/// and returns an interactive HTML page that sends `postMessage` to the opener window.
pub async fn handle_oauth2_callback(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OAuth2CallbackQuery>,
) -> impl IntoResponse {
    let (success, code, error_msg) = if let Some(err) = query.error {
        let desc = query.error_description.unwrap_or(err);
        (false, None, Some(desc))
    } else if let Some(code) = query.code {
        (true, Some(code), None)
    } else {
        (false, None, Some("未收到授权码或参数无效".to_string()))
    };

    let mut target_origin: Option<String> = None;
    if let Some(ref state_key) = query.state {
        let exists = {
            let map = state.pending_antigravity_oauth.read();
            if let Some(pending) = map.get(state_key) {
                if let Some(ref uri) = pending.redirect_uri {
                    if let Ok(parsed) = reqwest::Url::parse(uri) {
                        target_origin = Some(parsed.origin().ascii_serialization());
                    }
                }
                true
            } else {
                false
            }
        };

        if exists {
            let mut pending_map = state.pending_antigravity_oauth.write();
            if let Some(pending) = pending_map.get_mut(state_key) {
                // F5 (VULN-08): one-shot capture — never overwrite an
                // already-received code, never write into a consumed flow.
                // A second callback with a different code must not replace
                // the first (authorize consumed/replaced by the attacker).
                if success && pending.code.is_none() && !pending.consumed {
                    pending.code = code.clone();
                    pending.error = None;
                } else if !success {
                    pending.code = None;
                    pending.error = error_msg.clone();
                }
            }
        }
    }

    let html = render_oauth_callback_html(
        success,
        code.as_deref(),
        query.state.as_deref(),
        error_msg.as_deref(),
        target_origin.as_deref(),
    );

    let mut resp = (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html,
    )
        .into_response();

    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        header::HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-ancestors 'none'"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[utoipa::path(
    get,
    path = "/api/admin/oauth/antigravity/pending",
    params(AntigravityPendingQuery),
    responses(
        (status = 200, body = AntigravityPendingView),
        (status = 404, description = "OAuth state not found or expired")
    )
)]
pub async fn handle_admin_antigravity_pending(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AntigravityPendingQuery>,
) -> impl IntoResponse {
    // F5 (VULN-08): the OAuth authorization code is bearer-grade; only
    // admin-scope callers may read it. Readonly keeps the readiness flags but
    // never the code (`AntigravityPendingView.code` omits None via serde).
    let is_admin = {
        let cfg = state.config.read();
        let strict = matches!(cfg.auth_compat, ponyllm_config::AuthCompat::Strict);
        let entries = cfg.gateway_keys.clone();
        let legacy = cfg.api_key.clone();
        matches!(
            crate::auth::caller_scope(&headers, &entries, &legacy, strict),
            Some(ponyllm_config::KeyScope::Admin)
        )
    };
    let pending_map = state.pending_antigravity_oauth.read();
    if let Some(pending) = pending_map.get(&query.state) {
        let ready = pending.code.is_some() || pending.error.is_some();
        (
            StatusCode::OK,
            Json(AntigravityPendingView {
                state: query.state,
                ready,
                code: if is_admin { pending.code.clone() } else { None },
                error: pending.error.clone(),
            }),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": "OAuth 状态不存在或已过期", "code": "state_not_found"}})),
        )
            .into_response()
    }
}

#[utoipa::path(
    get,
    path = "/api/admin/proxy/status",
    responses(
        (status = 200, body = ProxyStatusView)
    )
)]
pub async fn handle_admin_proxy_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // 1. First check configured provider/gateway proxy if any
    let configured_proxy: Option<String> = {
        let cfg = state.config.read();
        cfg.proxy
            .clone()
            .or_else(|| cfg.providers.values().find_map(|p| p.proxy.clone()))
    };

    if let Some(cfg_proxy) = configured_proxy {
        let latency_ms = measure_proxy_latency(&cfg_proxy).await;
        let sanitized = ponyllm_core::sanitize_proxy_url(&cfg_proxy);
        if latency_ms.is_some() {
            return Json(ProxyStatusView {
                available: true,
                proxy_url: Some(sanitized.clone()),
                proxy_type: "configured".to_string(),
                description: format!("网关已配置出海代理 ({}) 运行中", sanitized),
                latency_ms,
                hint: "已生效。Antigravity 授权换票及后续模型调用均默认走此代理。".to_string(),
            });
        }
    }

    // 2. Next probe local pproxy (127.0.0.1:8899)
    let pproxy_addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8899));
    let pproxy_active =
        std::net::TcpStream::connect_timeout(&pproxy_addr, std::time::Duration::from_millis(50))
            .is_ok();

    if pproxy_active {
        let proxy_url = "http://127.0.0.1:8899".to_string();
        let latency_ms = measure_proxy_latency(&proxy_url).await;

        return Json(ProxyStatusView {
            available: true,
            proxy_url: Some(proxy_url),
            proxy_type: "pproxy".to_string(),
            description: "本地 pproxy 智能出海代理 (127.0.0.1:8899) 运行中".to_string(),
            latency_ms,
            hint: "已自动接管。Antigravity 授权换票及后续模型调用均默认走此代理。".to_string(),
        });
    }

    // 3. Check system/env proxy
    if let Some(sys_proxy) = ponyllm_core::detect_system_proxy() {
        let sanitized = ponyllm_core::sanitize_proxy_url(&sys_proxy);
        let latency_ms = measure_proxy_latency(&sys_proxy).await;
        return Json(ProxyStatusView {
            available: true,
            proxy_url: Some(sanitized.clone()),
            proxy_type: "system".to_string(),
            description: format!("系统/环境出海代理 ({}) 运行中", sanitized),
            latency_ms,
            hint: "已探测到系统代理。Antigravity 请求将使用此代理。".to_string(),
        });
    }

    // 4. No proxy found
    Json(ProxyStatusView {
        available: false,
        proxy_url: None,
        proxy_type: "none".to_string(),
        description: "未检测到本地出海代理".to_string(),
        latency_ms: None,
        hint: "Google 授权换票及模型调用需要海外代理。请在终端执行 `pproxy on` 启动代理后点击重新探测。".to_string(),
    })
}

pub(super) async fn measure_proxy_latency(proxy_url: &str) -> Option<u64> {
    let proxy = reqwest::Proxy::all(proxy_url).ok()?;
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(std::time::Duration::from_millis(1500))
        .build()
        .ok()?;

    let start = Instant::now();
    let resp = client
        .get("http://www.google.com/generate_204")
        .send()
        .await;

    if resp.is_ok() {
        Some(start.elapsed().as_millis() as u64)
    } else {
        None
    }
}

/// Validate that a redirect URI is acceptable for the Antigravity OAuth flow.
///
/// The Antigravity OAuth client (Google's official client, hardcoded in
/// `ponyllm_core::pool`) only registers loopback redirect URIs. Any public
/// domain — e.g. a deployed console origin — is rejected by Google with
/// `redirect_uri_mismatch`, so the deployed console (tokens.ponyjob.top)
/// must keep the callback in loopback form. Enforce the loopback shape
/// server-side so the console fails fast with an actionable message instead
/// of a confusing Google error, and so an attacker-supplied redirect_uri can
/// never be smuggled into the authorization link (security audit
/// 2026-09-13, "redirect_uri 白名单").
pub(crate) fn validate_antigravity_redirect_uri(uri: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(uri).map_err(|_| {
        let sanitized: String = uri.chars().take(64).filter(|c| !c.is_control()).collect();
        format!("redirect_uri 不是合法 URL: {sanitized}")
    })?;
    let scheme_ok = matches!(parsed.scheme(), "http" | "https");
    let host_ok = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1"));
    let path_ok = parsed.path() == "/oauth2callback";
    let no_query = parsed.query().is_none();
    let no_fragment = parsed.fragment().is_none();
    // The accepted string must be byte-identical to the canonical parse
    // (rejects dot-segments, trailing whitespace, explicit default port,
    // uppercase host, percent-encoded host tricks) and carry no userinfo:
    // what we validate must equal what we hand to Google, otherwise the user
    // gets Google's confusing redirect_uri_mismatch instead of the
    // actionable message below. Arbitrary loopback ports stay allowed — the
    // Antigravity client is a desktop-type client and Google accepts any
    // localhost port (verified: localhost:8080 reaches the consent screen).
    let canonical = parsed.as_str() == uri;
    let no_userinfo = parsed.username().is_empty() && parsed.password().is_none();
    let port_ok = parsed.port().map(|p| p != 0).unwrap_or(true);
    if scheme_ok
        && host_ok
        && path_ok
        && no_query
        && no_fragment
        && canonical
        && no_userinfo
        && port_ok
    {
        return Ok(());
    }
    Err(
        "redirect_uri 必须是本机回环地址（形如 http://localhost:<端口>/oauth2callback）。\
         Google Antigravity 官方 OAuth client 仅接受 localhost 回调，公网域名无法授权。\
         授权完成后若浏览器无法打开 localhost 回调页，请从地址栏复制完整链接粘贴到控制台输入框。"
            .to_string(),
    )
}

/// Pick the redirect_uri for the token exchange.
///
/// Precedence: the pasted callback URL wins because it carries the exact
/// `redirect_uri` Google bound the authorization code to — its port may
/// legitimately differ from the default (the CLI grabs the first free port in
/// 51121..51131, a local gateway may sit on 8080). The payload value is the
/// console fallback, and the loopback default is the last resort. Getting
/// this order wrong produces an RFC 6749 §4.1.3 redirect_uri mismatch at the
/// token endpoint even though both values are whitelisted.
pub(super) fn resolve_antigravity_redirect_uri(inferred: Option<String>, payload: Option<String>) -> String {
    inferred.or(payload).unwrap_or_else(|| {
        format!(
            "http://localhost:{}/oauth2callback",
            ponyllm_core::pool::DEFAULT_ANTIGRAVITY_OAUTH_REDIRECT_PORT
        )
    })
}

pub(super) fn reject_invalid_redirect_uri(msg: String) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": {"message": msg, "code": "invalid_redirect_uri"}})),
    )
        .into_response()
}

#[utoipa::path(get, path = "/api/admin/oauth/antigravity/auth-url", params(AntigravityAuthUrlQuery), responses((status = 200, body = AntigravityAuthUrlView)))]
pub async fn handle_admin_antigravity_auth_url(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AntigravityAuthUrlQuery>,
) -> impl IntoResponse {
    // auth-url seeds the in-memory pending OAuth map: treat it as a write
    // (same gate as authorize) so a read-only deployment cannot start new
    // OAuth bindings.
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp.into_response();
    }
    let redirect_uri = query.redirect_uri.unwrap_or_else(|| {
        format!(
            "http://localhost:{}/oauth2callback",
            ponyllm_core::pool::DEFAULT_ANTIGRAVITY_OAUTH_REDIRECT_PORT
        )
    });
    if let Err(msg) = validate_antigravity_redirect_uri(&redirect_uri) {
        return reject_invalid_redirect_uri(msg);
    }
    let state_key = query.state.unwrap_or_else(uuid_simple);

    // Register pending state with expiration cleanup (5 mins) and bounded LRU capacity (max 128)
    const MAX_PENDING_OAUTH: usize = 128;
    const PENDING_EXPIRATION_SECS: u64 = 300;

    {
        let mut pending_map = state.pending_antigravity_oauth.write();
        let now = Instant::now();
        pending_map
            .retain(|_, v| now.duration_since(v.created_at).as_secs() < PENDING_EXPIRATION_SECS);
        if pending_map.len() >= MAX_PENDING_OAUTH {
            if let Some(oldest_key) = pending_map
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                pending_map.remove(&oldest_key);
            }
        }
        pending_map.insert(
            state_key.clone(),
            crate::state::PendingAntigravityOAuth {
                created_at: now,
                code: None,
                error: None,
                redirect_uri: Some(redirect_uri.clone()),
                consumed: false,
            },
        );
    }

    let auth_url = ponyllm_core::pool::build_authorization_url(&redirect_uri, &state_key);

    Json(AntigravityAuthUrlView {
        auth_url,
        redirect_uri,
        state: state_key,
    })
    .into_response()
}

#[utoipa::path(post, path = "/api/admin/oauth/antigravity/authorize", request_body = AuthorizeAntigravityPayload, responses((status = 200, body = AuthorizeAntigravityResponse)))]
pub async fn handle_admin_authorize_antigravity(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<AuthorizeAntigravityPayload>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let _lock = state.admin_write_lock.lock().await;
    let (mut file, store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };

    let target_provider = match payload
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => p.to_string(),
        None => "antigravity".to_string(),
    };

    // 1. Synthesize effective proxy (payload -> store.provider -> store.gateway -> detect_system_proxy)
    let explicit_payload_proxy = payload
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let store_provider_proxy = file
        .providers
        .get(&target_provider)
        .and_then(|p| p.proxy.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let gateway_proxy = file
        .gateway
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let detected_proxy = ponyllm_core::detect_system_proxy();

    let effective_proxy: Option<String> = explicit_payload_proxy
        .map(|s| s.to_string())
        .or_else(|| store_provider_proxy.map(|s| s.to_string()))
        .or_else(|| gateway_proxy.map(|s| s.to_string()))
        .or(detected_proxy);

    // H2: the winning proxy steers the OAuth code exchange (Bearer-bearing
    // POST). Refuse hostile proxies here the same way provider writes do;
    // loopback stays allowed (local pproxy is the documented shape).
    if let Some(ref proxy_url) = effective_proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy_url) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }

    // 2. Parse OAuth input (extract code and potential redirect_uri, or catch Google error)
    let (code, inferred_redirect) = match ponyllm_core::pool::parse_oauth_callback_input(
        &payload.code_or_url,
    ) {
        Some(ponyllm_core::pool::ParsedOAuthCallback::Code {
            code, redirect_uri, ..
        }) => (code, redirect_uri),
        Some(ponyllm_core::pool::ParsedOAuthCallback::Error { error, description }) => {
            let msg = description.unwrap_or(error);
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("Google 授权未完成: {msg}"), "code": "oauth_denied"}})),
            )
                .into_response();
        }
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": "未能从输入中提取出有效的 OAuth Code，请确认输入是否完整。", "code": "invalid_code"}})),
            )
                .into_response();
        }
    };

    // The pasted callback URL carries the redirect_uri Google actually bound
    // the authorization code to — its port may legitimately differ from the
    // default (CLI picks the first free port in 51121..51131, a local gateway
    // may sit on 8080). `inferred_redirect` therefore wins over the payload
    // value; both pass the loopback whitelist below. Getting this order wrong
    // makes an RFC 6749 §4.1.3 redirect_uri mismatch at the token endpoint.
    let redirect_uri = resolve_antigravity_redirect_uri(inferred_redirect, payload.redirect_uri);

    // Loopback-only whitelist: the pasted callback URL or payload redirect_uri
    // must keep the loopback shape Google registers for this OAuth client
    // (same rule as auth-url). Fail fast before any code exchange.
    if let Err(msg) = validate_antigravity_redirect_uri(&redirect_uri) {
        return reject_invalid_redirect_uri(msg);
    }

    // 3. Build HTTP client with effective proxy for code exchange (Strict Fail-Closed)
    let http_client = if let Some(ref proxy_url) = effective_proxy {
        match ponyllm_core::executor::try_create_upstream_http_client_with_options(
            Some(proxy_url),
            false,
        ) {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("无法连接指定的出海代理: {e}"), "code": "invalid_proxy"}})),
                )
                    .into_response();
            }
        }
    } else {
        state.http_client_for_provider(&target_provider)
    };

    let auth_res = match ponyllm_core::pool::exchange_code_for_credential(
        &http_client,
        &code,
        &redirect_uri,
    )
    .await
    {
        Ok(res) => res,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("OAuth code exchange failed: {}", e), "code": "oauth_exchange_failed"}})),
            )
                .into_response();
        }
    };

    let final_id = if let Some(custom) = payload
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        custom.to_string()
    } else if let Some(ref email) = auth_res.email {
        format!("ag-{}", email)
    } else {
        format!("ag-account-{}", &uuid_simple()[..8])
    };

    let (provider_base_url, effective_priority, effective_weight) = {
        let p_sec = file
            .providers
            .entry(target_provider.clone())
            .or_insert_with(|| ProviderSection {
                rate_limits: None,
                base_url: ponyllm_core::pool::DEFAULT_ANTIGRAVITY_ENDPOINT.to_string(),
                default_model: "claude-sonnet-4-6".to_string(),
                strategy: "priority".to_string(),
                billing_mode: BillingMode::Metered,
                input_price: 0.0,
                cached_price: 0.0,
                output_price: 0.0,
                models: vec![
                    "claude-sonnet-4-6".to_string(),
                    "claude-opus-4-6".to_string(),
                    "gemini-2.5-flash".to_string(),
                    "gemini-2.5-pro".to_string(),
                ],
                default_protocol: Some(UpstreamProtocol::Antigravity),
                chat_url: None,
                responses_url: None,
                messages_url: None,
                proxy: None,
                timeout_secs: None,
                ttfb_timeout_secs: None,
                keys: vec![],
                model_configs: vec![],
                egress_pool: vec![],
                egress_strategy: ponyllm_config::default_egress_strategy(),
                retry_policy: Default::default(),
                spend_caps: Vec::new(),
                fallback_base_urls: Vec::new(),
                off_until: None,
            });

        // Ensure provider proxy is set to effective proxy if not configured,
        // guaranteeing egress IP consistency across data plane and RTR!
        if p_sec.proxy.is_none() {
            if let Some(ref proxy_url) = effective_proxy {
                p_sec.proxy = Some(proxy_url.clone());
            }
        }

        let effective_priority = payload
            .priority
            .unwrap_or_else(|| p_sec.keys.iter().map(|k| k.priority).max().unwrap_or(0) + 1);
        let effective_weight = payload.weight.unwrap_or(10);

        if let Some(existing_key) = p_sec.keys.iter_mut().find(|k| k.id == final_id) {
            existing_key.api_key = auth_res.credential.refresh_token.clone();
            if let Some(p) = payload.priority {
                existing_key.priority = p;
            }
            if let Some(w) = payload.weight {
                existing_key.weight = w;
            }
        } else {
            p_sec.keys.push(KeySection {
                id: final_id.clone(),
                api_key: auth_res.credential.refresh_token.clone(),
                account_id: None,
                priority: effective_priority,
                weight: effective_weight,
                spend_caps: Vec::new(),
                off_until: None,
            });
        }
        (p_sec.base_url.clone(), effective_priority, effective_weight)
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // 1. Update in-memory state.config for the provider FIRST so proxy configuration is live
    let p_sec = file.providers.get(&target_provider).unwrap();
    {
        let mut gw_cfg = state.config.write();
        let entry = gw_cfg
            .providers
            .entry(target_provider.clone())
            .or_insert_with(|| ProviderConfig {
                rate_limits: None,
                base_url: p_sec.base_url.clone(),
                default_model: p_sec.default_model.clone(),
                strategy: p_sec.strategy.clone(),
                billing_mode: p_sec.billing_mode,
                input_price: p_sec.input_price,
                cached_price: p_sec.cached_price,
                output_price: p_sec.output_price,
                models: p_sec.models.clone(),
                model_specs: vec![],
                default_protocol: p_sec.default_protocol,
                chat_url: p_sec.chat_url.clone(),
                responses_url: p_sec.responses_url.clone(),
                messages_url: p_sec.messages_url.clone(),
                proxy: p_sec.proxy.clone(),
                timeout_secs: p_sec.timeout_secs,
                ttfb_timeout_secs: p_sec.ttfb_timeout_secs,
                egress_pool: p_sec.egress_pool.clone(),
                egress_strategy: p_sec.egress_strategy.clone(),
                spend_caps: p_sec.spend_caps.clone(),
                key_spend_caps: p_sec
                    .keys
                    .iter()
                    .filter(|k| !k.spend_caps.is_empty())
                    .map(|k| (k.id.clone(), k.spend_caps.clone()))
                    .collect(),
                configured_key_ids: p_sec.keys.iter().map(|k| k.id.clone()).collect(),
                fallback_base_urls: p_sec.fallback_base_urls.clone(),
                off_until: p_sec.off_until,
            });
        entry.default_protocol = p_sec.default_protocol;
        entry.proxy = p_sec.proxy.clone();
        entry.timeout_secs = p_sec.timeout_secs;
        entry.ttfb_timeout_secs = p_sec.ttfb_timeout_secs;
        for m in &p_sec.models {
            if !entry.models.contains(m) {
                entry.models.push(m.clone());
            }
        }
    }

    // 2. NOW construct TokenManager with the proxy-aware HTTP client, ensuring 100% Egress IP consistency
    let mgr = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
        &final_id,
        auth_res.credential.clone(),
        state.http_client_for_provider(&target_provider),
    ));
    attach_rotation_hook(&state, &target_provider, &mgr);
    {
        let mut pools = state.pools.write();
        let pool = pools.entry(target_provider.clone()).or_insert_with(|| {
            // Reuse the canonical mapping (sticky default + warn on unknown).
            let strat = parse_pool_strategy(&p_sec.strategy);
            Arc::new(KeyPool::new(&target_provider, strat))
        });
        let entry = ApiKeyEntry::new_antigravity(
            &final_id,
            mgr.clone(),
            effective_priority,
            effective_weight,
        );
        pool.add_key(entry);
    }

    // Clean up consumed pending state (F5 one-shot: mark consumed, then drop
    // the entry so no later callback can re-inject into this flow).
    if let Some(ref st) = payload.state {
        let mut m = state.pending_antigravity_oauth.write();
        if let Some(p) = m.get_mut(st) {
            p.consumed = true;
        }
        m.remove(st);
    }

    // Best-effort quota fetch using the ready token manager.
    // H2: gate the endpoint first — a hostile provider base_url must not
    // receive the fresh Bearer token. On block, skip quota (None) but keep
    // the authorized key (the credential itself is already stored).
    let quota_allowed = crate::egress::check_probe_url(&provider_base_url)
        .await
        .is_ok();
    if !quota_allowed {
        tracing::warn!(
            provider = %target_provider,
            "skipping post-authorize quota fetch: endpoint blocked by egress policy"
        );
    }
    let (quota, quota_groups) = if quota_allowed {
        // H2 red-team B2: same no-redirect probe client as the dial paths.
        let probe_client = state.probe_http_client_for_provider(&target_provider);
        match tokio::time::timeout(
            std::time::Duration::from_secs(4),
            mgr.with_client(&probe_client)
                .fetch_quota(Some(&provider_base_url)),
        )
        .await
        {
            Ok(Ok(snapshot)) => {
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
                                format!("{}小时{}分后", dur.num_hours(), dur.num_minutes() % 60)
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

                let groups_view = snapshot.quota_groups.map(|groups| {
                    groups
                        .into_iter()
                        .map(|g| AntigravityQuotaGroupView {
                            display_name: g.display_name,
                            description: g.description,
                            buckets: g
                                .buckets
                                .into_iter()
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
                                                Some(bj_dt.format("%Y-%m-%d %H:%M:%S").to_string()),
                                                Some(diff),
                                            )
                                        }
                                        None => (None, None),
                                    };
                                    AntigravityQuotaBucketView {
                                        bucket_id: b.bucket_id,
                                        window: b.window,
                                        remaining_fraction: b.remaining_fraction,
                                        reset_time: b.reset_time.map(|t| t.to_rfc3339()),
                                        reset_time_beijing: bj_time,
                                        time_until_reset: rem_desc,
                                        display_name: b.display_name,
                                        description: b.description,
                                    }
                                })
                                .collect(),
                        })
                        .collect()
                });

                (Some(list), groups_view)
            }
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    let mut resp = (
        StatusCode::OK,
        Json(AuthorizeAntigravityResponse {
            provider: target_provider,
            id: final_id,
            email: auth_res.email,
            config_version: new_ver,
            quota,
            quota_groups,
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UpstreamModelItem {
    pub id: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UpstreamModelsView {
    pub provider: String,
    pub source: String,
    pub models: Vec<UpstreamModelItem>,
}

/// Normalize an OpenAI-style models-list URL from a provider base URL.
pub(super) fn upstream_models_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/models") {
        return trimmed.to_string();
    }
    if trimmed.ends_with("/v1") {
        return format!("{trimmed}/models");
    }
    format!("{trimmed}/v1/models")
}

/// Native Gemini models-list URL: `{base}/models?pageSize=<n>`.
///
/// Gemini's version root is `/v1beta` (not the OpenAI `/v1`), so
/// [`upstream_models_url`] does not apply. A trailing `/models` on the base is
/// tolerated (the shape operators copy from a listing response). `pageSize`
/// keeps the admin listing to one page: 1000 for the model picker, 1 for the
/// dial-test probe.
pub(super) fn gemini_models_url(base_url: &str, page_size: u32) -> String {
    let trimmed = base_url.trim_end_matches('/');
    let base = trimmed.strip_suffix("/models").unwrap_or(trimmed);
    format!("{base}/models?pageSize={page_size}")
}

/// Single-line, char-boundary-safe snippet of an upstream error body for admin
/// views: at most 200 chars (never panics on multi-byte UTF-8, never echoes
/// newlines into a toast).
pub(super) fn summarize_upstream_body(body: &str) -> String {
    let one_line: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = one_line.chars().take(200).collect();
    if one_line.chars().count() > 200 {
        out.push('…');
    }
    out
}

/// List models offered by the provider's upstream (`source: "quota"` for
/// Antigravity, `"upstream"` for OpenAI-style `/models` and native Gemini
/// `{base}/models`).
/// Providers without a listable interface answer 404 so the console can fall
/// back to manual entry with a toast instead of a picker modal.
#[utoipa::path(get, path = "/api/admin/providers/{name}/upstream-models", params(("name" = String, Path)), responses((status = 200, body = UpstreamModelsView)))]
pub async fn handle_admin_provider_upstream_models(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let unsupported = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{name}' does not expose an upstream models interface"), "code": "upstream-models-unsupported"}})),
        )
            .into_response()
    };
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
        )
            .into_response()
    };

    let (base_url, default_protocol) = {
        let cfg = state.config.read();
        let Some(p) = cfg.providers.get(&name) else {
            return not_found();
        };
        (p.base_url.clone(), p.default_protocol)
    };

    // Antigravity: available models come from the quota probe, not HTTP.
    if default_protocol == Some(UpstreamProtocol::Antigravity) {
        // H2: same gate as the dial-test agy path — fetch_quota POSTs the
        // Bearer token to {base_url}/v1internal:…
        if let Err(reason) = crate::egress::check_probe_url(&base_url).await {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("upstream target blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
        let (file, _store_version) = match load_store_config(&state).await {
            Ok((f, ver)) => (f, ver),
            Err(resp) => return resp,
        };
        let Some(p_sec) = file.providers.get(&name) else {
            return not_found();
        };
        let Some(key_sec) = p_sec
            .keys
            .iter()
            .find(|k| k.is_antigravity(p_sec.default_protocol, &name))
        else {
            return unsupported();
        };
        let pool_mgr = {
            let pools = state.pools.read();
            pools.get(&name).and_then(|pool| {
                pool.snapshot_keys()
                    .into_iter()
                    .find(|entry| entry.id == key_sec.id)
                    .and_then(|entry| entry.antigravity_manager())
            })
        };
        let mgr = if let Some(m) = pool_mgr {
            m
        } else {
            let cred = match key_sec.to_antigravity_credential() {
                Ok(c) => c,
                Err(_) => return unsupported(),
            };
            let m = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
                &key_sec.id,
                cred,
                state.http_client_for_provider(&name),
            ));
            attach_rotation_hook(&state, &name, &m);
            m
        };
        return match mgr
            .with_client(&state.probe_http_client_for_provider(&name))
            .fetch_quota(Some(&base_url))
            .await {
            Ok(snapshot) => {
                let mut ids: Vec<String> = snapshot.models.keys().cloned().collect();
                ids.sort();
                Json(UpstreamModelsView {
                    provider: name.clone(),
                    source: "quota".to_string(),
                    models: ids.into_iter().map(|id| UpstreamModelItem { id }).collect(),
                })
                .into_response()
            }
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"message": format!("upstream quota probe failed: {e}"), "code": "upstream-models-unavailable"}})),
            )
                .into_response(),
        };
    }

    // Gemini Developer API: the listing lives at `GET {base}/models` and is
    // authenticated with the static key in `x-goog-api-key` (a Bearer token is
    // not Gemini auth). Probed through the provider-effective egress client
    // (same proxy/exit IP as the data plane) with no redirects.
    if default_protocol == Some(UpstreamProtocol::Gemini) {
        let (file, _store_version) = match load_store_config(&state).await {
            Ok((f, ver)) => (f, ver),
            Err(resp) => return resp,
        };
        let Some(p_sec) = file.providers.get(&name) else {
            return not_found();
        };
        let Some(raw_key) = p_sec
            .keys
            .iter()
            .find(|k| !k.is_antigravity(p_sec.default_protocol, &name))
            .map(|k| k.api_key.clone())
        else {
            // A Gemini listing needs a static key; without one there is nothing
            // to authenticate with. Say so explicitly instead of the generic
            // "unsupported interface" 404 (the interface does exist).
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {
                    "message": format!("provider '{name}' has no API key configured; add a key before listing upstream models"),
                    "code": "provider_has_no_key"
                }})),
            )
                .into_response();
        };

        let url = gemini_models_url(&base_url, 1000);
        // H2: same resolve-then-check as the dial-test above.
        if let Err(reason) = crate::egress::check_probe_url(&url).await {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("upstream target blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
        let client = state.probe_http_client_for_provider(&name);
        let resp = match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client
                .get(&url)
                .header("x-goog-api-key", raw_key.as_str())
                .header(header::USER_AGENT, "ponyllm-admin/0.1")
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"message": format!("upstream models request failed: {}", summarize_upstream_body(&e.to_string())), "code": "upstream-models-unavailable"}})),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"message": "upstream models request timed out", "code": "upstream-models-unavailable"}})),
                )
                    .into_response();
            }
        };
        let status = resp.status();
        let raw_body = match resp.text().await {
            Ok(t) => t,
            Err(_) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"message": "upstream models response body could not be read", "code": "upstream-models-unavailable"}})),
                )
                    .into_response();
            }
        };
        if !status.is_success() {
            // 401/403 = the key itself was rejected; everything else = the
            // listing endpoint failed. Both surface the upstream status and a
            // body snippet so the console can toast the real cause instead of
            // a generic failure.
            let code = if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                "upstream-auth-failed"
            } else {
                "upstream-models-unavailable"
            };
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {
                    "message": format!(
                        "upstream models request failed: HTTP {} {}",
                        status.as_u16(),
                        summarize_upstream_body(&raw_body)
                    ),
                    "code": code
                }})),
            )
                .into_response();
        }
        let body: serde_json::Value = match serde_json::from_str(&raw_body) {
            Ok(v) => v,
            Err(_) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"message": "upstream models response was not JSON", "code": "upstream-models-unavailable"}})),
                )
                    .into_response();
            }
        };
        // `{"models": [{"name": "models/gemini-3.8-flash", ...}]}` — the
        // `models/` prefix is a resource-name scoping detail, not part of the
        // model id callers configure.
        let mut ids: Vec<String> = body
            .get("models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("name").and_then(|v| v.as_str()))
                    .map(|n| n.trim().strip_prefix("models/").unwrap_or(n.trim()).to_string())
                    .filter(|id| !id.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids.dedup();
        return Json(UpstreamModelsView {
            provider: name.clone(),
            source: "upstream".to_string(),
            models: ids.into_iter().map(|id| UpstreamModelItem { id }).collect(),
        })
        .into_response();
    }

    // Anthropic-native providers expose no generic list contract here.
    if default_protocol == Some(UpstreamProtocol::Anthropic) {
        return unsupported();
    }

    // Chat / Responses / unset: OpenAI-style GET {base}/v1/models.
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let Some(p_sec) = file.providers.get(&name) else {
        return not_found();
    };
    let Some(raw_key) = p_sec
        .keys
        .iter()
        .find(|k| !k.is_antigravity(p_sec.default_protocol, &name))
        .map(|k| k.api_key.clone())
    else {
        return unsupported();
    };

    let url = upstream_models_url(&base_url);
    // H2: same resolve-then-check as the dial-test above.
    if let Err(reason) = crate::egress::check_probe_url(&url).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": format!("upstream target blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
        )
            .into_response();
    }
    // H2: no-redirect probe client (see dial-test above).
    let client = crate::egress::probe_http_client();
    let resp = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.get(&url).bearer_auth(raw_key).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        _ => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"message": "upstream models request failed or timed out", "code": "upstream-models-unavailable"}})),
            )
                .into_response();
        }
    };
    if !resp.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"message": format!("upstream models request failed: HTTP {}", resp.status()), "code": "upstream-models-unavailable"}})),
        )
            .into_response();
    }
    let body: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": {"message": "upstream models response was not JSON", "code": "upstream-models-unavailable"}})),
            )
                .into_response();
        }
    };
    let mut ids: Vec<String> = body
        .get("data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    Json(UpstreamModelsView {
        provider: name.clone(),
        source: "upstream".to_string(),
        models: ids.into_iter().map(|id| UpstreamModelItem { id }).collect(),
    })
    .into_response()
}

// ---------- router ----------
