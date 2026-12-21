#![allow(unused_imports)]
use crate::error::{CoreError, GatewayErrorKind, Result};
use crate::pool::{ApiKeyEntry, EgressEntry, EgressPool, KeyPool, KeyState, PoolErrorType};
use crate::telemetry::{GatewayEvent, StageTimings};
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};


use super::*;

/// Default total wall-clock budget for one upstream call: 20 minutes.
/// Long-thinking streams routinely exceed the legacy 120s budget; the
/// gateway complements it with TTFB + tail-stall detection so a genuinely
/// dead stream still fails fast instead of pinning the connection for the
/// whole budget.
pub const DEFAULT_UPSTREAM_TOTAL_TIMEOUT: Duration = Duration::from_secs(1200);

/// TTFB guard: the upstream must deliver response headers within this budget
/// or the attempt is judged dead (TRANSPORT) and failover kicks in. Far
/// smaller than the total budget because a healthy provider starts emitting
/// headers in seconds, while the *body* may legitimately stream for 20 min.
/// Sanitize a proxy URL for safe logging and display, redacting any username/password.
pub fn sanitize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        if let Ok(mut url) = reqwest::Url::parse(trimmed) {
            if url.password().is_some() {
                let _ = url.set_password(Some("***"));
            }
            if !url.username().is_empty() {
                let _ = url.set_username("***");
            }
            return url.to_string();
        }
    }
    if let Some((_userinfo, host)) = trimmed.split_once('@') {
        format!("***@{}", host)
    } else {
        trimmed.to_string()
    }
}

/// N1 (security): whether a caller-supplied Antigravity `requestId` may be
/// forwarded verbatim.
///
/// The value is promoted to the `requestId` HTTP header and flows into the
/// request log / trace pipeline, so a hostile body must not be able to inject
/// CR/LF, spaces, `;`/`?` or an arbitrarily long payload. Only the canonical
/// `agent/...` character set is accepted, capped at 128 chars (the canonical
/// `agent/<uuid>/<millis>/traj-default/1` form is ~71 chars); anything else is
/// replaced by a gateway-generated value.
pub(super) fn is_safe_antigravity_request_id(value: &str) -> bool {
    const MAX_LEN: usize = 128;
    !value.is_empty()
        && value.len() <= MAX_LEN
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-'))
}

/// Canonical gateway-generated Antigravity `requestId`
/// (`agent/<uuid>/<millis>/traj-default/1`, ~71 chars).
///
/// Used both for the `requestId` header and for rewriting an illegal
/// client-supplied body value, so header and body always carry the same id.
pub(super) fn generated_antigravity_request_id() -> String {
    format!(
        "agent/{}/{}/traj-default/1",
        uuid::Uuid::new_v4(),
        chrono::Utc::now().timestamp_millis()
    )
}

pub const DEFAULT_UPSTREAM_TTFB_TIMEOUT: Duration = Duration::from_secs(90);

/// Create an optimized, connection-pooled HTTP client for upstream LLM providers.
/// Enables TCP nodelay, Keep-Alive probing, and idle connection reuse to minimize TTFT.
/// By default, disables system environment proxies (`http_proxy`/`https_proxy`) to isolate
/// the gateway from ambient terminal proxy environments.
pub fn create_upstream_http_client() -> reqwest::Client {
    create_upstream_http_client_with_timeout(None, false, DEFAULT_UPSTREAM_TOTAL_TIMEOUT)
}

/// Create an upstream HTTP client with optional explicit proxy URL and system proxy inheritance flag (returns Result).
pub fn try_create_upstream_http_client_with_options(
    proxy_url: Option<&str>,
    use_system_proxy: bool,
) -> std::result::Result<reqwest::Client, String> {
    try_create_upstream_http_client_with_timeout(
        proxy_url,
        use_system_proxy,
        DEFAULT_UPSTREAM_TOTAL_TIMEOUT,
    )
}

/// Variant with an explicit total-budget override (per-gateway/provider/model).
pub fn try_create_upstream_http_client_with_timeout(
    proxy_url: Option<&str>,
    use_system_proxy: bool,
    total_timeout: Duration,
) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(total_timeout)
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(60))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        // VULN-07/F6: the data plane must never follow upstream redirects —
        // an attacker-controllable public base_url that passes the egress
        // gate could otherwise 302 (or rebind) to a metadata/private target
        // AFTER the check. Redirects surface as errors, same as probes.
        .redirect(reqwest::redirect::Policy::none());

    if !use_system_proxy {
        builder = builder.no_proxy();
    }

    if let Some(proxy_str) = proxy_url {
        let trimmed = proxy_str.trim();
        if !trimmed.is_empty() {
            let proxy = reqwest::Proxy::all(trimmed).map_err(|e| {
                format!("无法解析代理地址 '{}': {}", sanitize_proxy_url(trimmed), e)
            })?;
            let proxy = proxy.no_proxy(reqwest::NoProxy::from_string("localhost,127.0.0.1"));
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| format!("构建 HTTP Client 失败: {}", e))
}

pub fn create_upstream_http_client_with_options(
    proxy_url: Option<&str>,
    use_system_proxy: bool,
) -> reqwest::Client {
    create_upstream_http_client_with_timeout(
        proxy_url,
        use_system_proxy,
        DEFAULT_UPSTREAM_TOTAL_TIMEOUT,
    )
}

/// Variant that forces HTTP/1.1-only transport for hosts experiencing HTTP/2
/// framing, GOAWAY, RST_STREAM, ALPN, or TLS compatibility issues.
pub fn try_create_http1_only_upstream_http_client_with_timeout(
    proxy_url: Option<&str>,
    use_system_proxy: bool,
    total_timeout: Duration,
) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .http1_only()
        .timeout(total_timeout)
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(60))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        .redirect(reqwest::redirect::Policy::none());

    if !use_system_proxy {
        builder = builder.no_proxy();
    }

    if let Some(proxy_str) = proxy_url {
        let trimmed = proxy_str.trim();
        if !trimmed.is_empty() {
            let proxy = reqwest::Proxy::all(trimmed).map_err(|e| {
                format!("无法解析代理地址 '{}': {}", sanitize_proxy_url(trimmed), e)
            })?;
            let proxy = proxy.no_proxy(reqwest::NoProxy::from_string("localhost,127.0.0.1"));
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| format!("构建 HTTP/1.1 Client 失败: {}", e))
}

/// Non-fallible HTTP/1.1-only upstream client with explicit total-budget override.
pub fn create_http1_only_upstream_http_client_with_timeout(
    proxy_url: Option<&str>,
    use_system_proxy: bool,
    total_timeout: Duration,
) -> reqwest::Client {
    match try_create_http1_only_upstream_http_client_with_timeout(
        proxy_url,
        use_system_proxy,
        total_timeout,
    ) {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Failed to create HTTP/1.1-only proxy client, falling back to direct HTTP/1.1 client"
            );
            reqwest::Client::builder()
                .http1_only()
                .timeout(total_timeout)
                .connect_timeout(Duration::from_secs(10))
                .tcp_nodelay(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| fallback_direct_client(total_timeout))
        }
    }
}

/// Non-fallible variant with an explicit total-budget override.
pub fn create_upstream_http_client_with_timeout(
    proxy_url: Option<&str>,
    use_system_proxy: bool,
    total_timeout: Duration,
) -> reqwest::Client {
    match try_create_upstream_http_client_with_timeout(proxy_url, use_system_proxy, total_timeout) {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to create configured proxy client, falling back to direct");
            fallback_direct_client(total_timeout)
        }
    }
}

/// Direct-dial fallback client used when the configured proxy cannot be built.
///
/// Three invariants, all security-relevant:
/// - **no ambient proxy**: `Client::default()` / `unwrap_or_default()` inherit
///   `*_PROXY` env vars, which would route a request the gateway never
///   validated (egress de-coupling) — the fallback is always an explicit
///   `.no_proxy()` builder and never a default client;
/// - **bounded waits**: an un-timed client can hang forever on a black-holed
///   upstream, so it carries the requested total budget and the probe's
///   connect budget ([`EGRESS_PROBE_TIMEOUT`], 3s);
/// - **no redirects**: same VULN-07/F6 discipline as the primary builder.
pub(super) fn fallback_direct_client(total_timeout: Duration) -> reqwest::Client {
    let build = |timeout: Option<Duration>| {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(EGRESS_PROBE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(budget) = timeout {
            builder = builder.timeout(budget);
        }
        builder.build()
    };
    match build(Some(total_timeout)) {
        Ok(client) => client,
        Err(e) => {
            tracing::error!(error = %e, "Failed to build the direct fallback client with a total budget; retrying without it");
            match build(None) {
                Ok(client) => client,
                Err(e) => {
                    tracing::error!(error = %e, "Direct fallback client unavailable; using an explicit no-proxy minimal client");
                    // Last resort: still never a default (env-proxy) client.
                    reqwest::Client::builder()
                        .no_proxy()
                        .build()
                        .unwrap_or_else(|_| reqwest::Client::new())
                }
            }
        }
    }
}

/// Probe-only variant of the upstream client (H2 red-team B2): same proxy
/// semantics as [`create_upstream_http_client_with_options`] (so the probe
/// shares the data plane's egress IP — P0-7 consistency), but with NO
/// redirect following and short timeouts. An attacker-controlled public
/// `base_url` that passes the egress gate must not 302 to a
/// metadata/private target afterwards; redirect attempts surface as errors
/// instead of being followed.
pub fn create_probe_http_client_with_options(proxy_url: Option<&str>) -> reqwest::Client {
    let builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .tcp_nodelay(true)
        .redirect(reqwest::redirect::Policy::none());
    let builder = match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(trimmed) => match reqwest::Proxy::all(trimmed) {
            Ok(proxy) => {
                let proxy = proxy.no_proxy(reqwest::NoProxy::from_string("localhost,127.0.0.1"));
                builder.proxy(proxy)
            }
            Err(e) => {
                tracing::warn!(error = %e, proxy = %sanitize_proxy_url(trimmed), "Invalid probe proxy, probing direct");
                builder.no_proxy()
            }
        },
        None => builder.no_proxy(),
    };
    builder.build().unwrap_or_default()
}

/// Detects system proxy settings dynamically without hardcoding ports.
///
/// Priority order:
/// 1. Environment variables (`HTTPS_PROXY`, `https_proxy`, `HTTP_PROXY`, `http_proxy`, `ALL_PROXY`, `all_proxy`)
/// 2. User proxy environment file (`~/.pony/proxy.env`)
/// 3. Local active proxy ports probe (`127.0.0.1` on common ports: 8899, 7890, 10808, 10809, 7897, 1080)
pub fn detect_system_proxy() -> Option<String> {
    // 1. Environment variables
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(normalize_proxy_url(trimmed));
            }
        }
    }

    // 2. ~/.pony/proxy.env
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let env_file = std::path::Path::new(&home).join(".pony").join("proxy.env");
        if env_file.is_file() {
            if let Ok(content) = std::fs::read_to_string(&env_file) {
                for line in content.lines() {
                    let line = line.trim();
                    if line.starts_with('#') || line.is_empty() {
                        continue;
                    }
                    let stripped = line.strip_prefix("export ").unwrap_or(line).trim();
                    for prefix in [
                        "https_proxy=",
                        "HTTPS_PROXY=",
                        "http_proxy=",
                        "HTTP_PROXY=",
                        "all_proxy=",
                        "ALL_PROXY=",
                    ] {
                        if let Some(val) = stripped.strip_prefix(prefix) {
                            let clean = val.trim().trim_matches('\'').trim_matches('"').trim();
                            if !clean.is_empty() {
                                return Some(normalize_proxy_url(clean));
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Probing common local proxy ports with fast timeout (30ms)
    // Exclude 8080 (PonyLLM's default gateway port) to prevent self-looping
    const COMMON_LOCAL_PORTS: &[u16] = &[8899, 7890, 10808, 10809, 7897, 1080];
    for &port in COMMON_LOCAL_PORTS {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(30)).is_ok()
        {
            return Some(format!("http://127.0.0.1:{}", port));
        }
    }

    None
}

pub(super) fn normalize_proxy_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("socks5://")
    {
        trimmed.to_string()
    } else {
        format!("http://{}", trimmed)
    }
}

