//! Request/response payloads shared across control-plane and data-plane traits.

use crate::error::PluginError;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::pin::Pin;
use utoipa::ToSchema;

fn redact_headers(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(k, _)| (k.as_str(), "<redacted>"))
        .collect()
}

/// Redact userinfo, query, and fragment from a URL-like endpoint or proxy string for safe logging/display.
pub fn redact_url_for_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(scheme_pos) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_pos + 3];
        let rest = &trimmed[scheme_pos + 3..];
        let path_start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..path_start];
        let host_port = authority
            .rsplit_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(authority);
        let path_only = rest[path_start..]
            .split(['?', '#'])
            .next()
            .unwrap_or("");
        return format!("{scheme}{host_port}{path_only}");
    }
    trimmed.split(['?', '#']).next().unwrap_or("").to_string()
}

/// Request passed to [`crate::AuthProvider::resolve_credential`].
#[derive(Clone, Serialize, Deserialize)]
pub struct AuthResolveRequest {
    pub provider_id: String,
    pub account_id: String,
    #[serde(default)]
    pub force_refresh: bool,
    /// Optional secret material supplied by the host's encrypted credential store
    /// (e.g. API key or refresh token). Plugins must never persist plaintext secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_material: Option<String>,
    #[serde(default)]
    pub config: serde_json::Value,
}

impl fmt::Debug for AuthResolveRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthResolveRequest")
            .field("provider_id", &self.provider_id)
            .field("account_id", &self.account_id)
            .field("force_refresh", &self.force_refresh)
            .field(
                "secret_material",
                &self.secret_material.as_ref().map(|_| "<redacted>"),
            )
            .field("config", &"<redacted>")
            .finish()
    }
}

/// Resolved outbound authentication headers returned by a plugin.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthCredential {
    /// HTTP headers to attach to the upstream request (e.g. `Authorization: Bearer ...`).
    pub headers: Vec<(String, String)>,
    /// Optional expiry timestamp so the host can proactively refresh before expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Optional human-readable account label/email for observability (never raw secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hint: Option<String>,
}

impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthCredential")
            .field("headers", &redact_headers(&self.headers))
            .field("expires_at", &self.expires_at)
            .field("account_hint", &self.account_hint)
            .finish()
    }
}

/// One quota window (e.g. 5-hour rolling window, daily cap, weekly cap).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct QuotaWindowSnapshot {
    /// Stable window identifier (e.g. `"5h"`, `"weekly"`, `"daily"`).
    pub window_id: String,
    /// Human-readable display label (e.g. `"5h Rolling"`, `"Weekly"`).
    pub label: String,
    /// Remaining fraction clamped to `0.0..=1.0`.
    pub remaining_fraction: f64,
    /// Expected reset timestamp, if reported by the upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub resets_at: Option<DateTime<Utc>>,
    /// Total window duration in seconds (e.g. `18000` for 5h, `604800` for 7d).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_secs: Option<u64>,
    #[serde(default)]
    pub exhausted: bool,
    #[schema(value_type = String)]
    pub captured_at: DateTime<Utc>,
}

/// Aggregated quota snapshot for one account/subscription returned by [`crate::QuotaProbe`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct QuotaSnapshot {
    pub account_id: String,
    #[serde(default)]
    pub windows: Vec<QuotaWindowSnapshot>,
    #[serde(default = "default_true")]
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ineligible_reason: Option<String>,
    #[schema(value_type = String)]
    pub probed_at: DateTime<Utc>,
}

fn default_true() -> bool {
    true
}

/// Request passed to [`crate::UpstreamTransport::resolve_egress`].
#[derive(Clone, Serialize, Deserialize)]
pub struct EgressResolveRequest {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    #[serde(default)]
    pub config: serde_json::Value,
}

impl fmt::Debug for EgressResolveRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressResolveRequest")
            .field("provider_id", &self.provider_id)
            .field("account_id", &self.account_id)
            .field("model", &self.model)
            .field("session_key", &self.session_key)
            .field("config", &"<redacted>")
            .finish()
    }
}

/// Resolved outbound network route returned by an egress/proxy plugin.
/// The host MUST still validate `proxy_url` / `upstream_url_override` against
/// `ponyllm-server`'s SSRF egress guard before dialing.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EgressRoute {
    /// Optional forward proxy URL (`http(s)://...` or `socks5://...`); `None` means direct dial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// Optional per-request upstream base URL override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_url_override: Option<String>,
    /// Optional extra headers required by the egress/proxy channel.
    #[serde(default)]
    pub extra_headers: Vec<(String, String)>,
    /// Optional sticky session identifier for affinity tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_sticky_key: Option<String>,
    /// Optional route cache TTL in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

impl fmt::Debug for EgressRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressRoute")
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_url_for_display),
            )
            .field(
                "upstream_url_override",
                &self
                    .upstream_url_override
                    .as_deref()
                    .map(redact_url_for_display),
            )
            .field("extra_headers", &redact_headers(&self.extra_headers))
            .field("session_sticky_key", &self.session_sticky_key)
            .field("ttl_secs", &self.ttl_secs)
            .finish()
    }
}

/// Model entry discovered by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PluginModelEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

/// Data-plane invocation request (only used when `manifest.supports_data_plane == true`).
#[derive(Clone, Serialize, Deserialize)]
pub struct InvokeRequest {
    pub protocol: String,
    pub path: String,
    pub method: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body: serde_json::Value,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default)]
    pub config: serde_json::Value,
}

impl fmt::Debug for InvokeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InvokeRequest")
            .field("protocol", &self.protocol)
            .field("path", &self.path)
            .field("method", &self.method)
            .field("headers", &redact_headers(&self.headers))
            .field("stream", &self.stream)
            .field("account_id", &self.account_id)
            .field("config", &"<redacted>")
            .finish()
    }
}

/// Byte stream type for SSE/chunked data-plane plugin responses.
pub type PluginByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, PluginError>> + Send>>;

/// Body returned by a data-plane plugin invocation.
pub enum InvokeBody {
    Buffered(Bytes),
    Stream(PluginByteStream),
}

/// Data-plane invocation response.
pub struct InvokeResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: InvokeBody,
}

/// Health status of a plugin instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginHealthStatus {
    Healthy,
    Degraded,
    Unhealthy,
    Disabled,
}

/// Structured plugin health probe result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PluginHealth {
    pub status: PluginHealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[schema(value_type = String)]
    pub checked_at: DateTime<Utc>,
}

impl PluginHealth {
    pub fn healthy(latency_ms: Option<u64>) -> Self {
        Self {
            status: PluginHealthStatus::Healthy,
            latency_ms,
            message: None,
            checked_at: Utc::now(),
        }
    }

    pub fn unhealthy(message: impl Into<String>) -> Self {
        Self {
            status: PluginHealthStatus::Unhealthy,
            latency_ms: None,
            message: Some(message.into()),
            checked_at: Utc::now(),
        }
    }
}
