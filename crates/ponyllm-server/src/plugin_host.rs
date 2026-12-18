//! External Sidecar Plugin Host (`ExternalPluginAdapter`, Stage 2).
//!
//! Bridges out-of-process plugins (Node.js / Python / Go SDK wrappers, community
//! subscription auth plugins, or dynamic proxy providers) into `ponyllm`'s
//! orthogonal `ponyllm-plugin-sdk` traits over loopback HTTP.
//!
//! Security guardrails:
//! - Sidecar endpoints are restricted to loopback (`127.0.0.1`, `::1`, `localhost`)
//!   unless `PONYLLM_PLUGIN_ALLOW_REMOTE=1` is explicitly set (in which case HTTPS
//!   is mandatory and `crate::egress::check_probe_url` is re-checked per request).
//! - HTTP redirects are disabled (`redirect::Policy::none()`) to close SSRF
//!   redirect bypasses.
//! - Every `EgressRoute` returned by a sidecar is validated through both fast
//!   checks and async DNS-resolving SSRF checks.
//! - Returned headers are validated via `http::header::{HeaderName, HeaderValue}`
//!   and filtered against hop-by-hop / sensitive names.

use async_trait::async_trait;
use axum::http::header::{HeaderName, HeaderValue};
use bytes::Bytes;
use futures_util::StreamExt;
use ponyllm_plugin_sdk::{
    is_api_version_compatible, is_valid_plugin_id, redact_url_for_display, AuthCredential,
    AuthProvider, AuthResolveRequest, EgressResolveRequest, EgressRoute, InvokeBody,
    InvokeRequest, InvokeResponse, PluginCapability, PluginError, PluginHealth, PluginKind,
    PluginManifest, PluginModelEntry, PluginResult, ProviderPlugin, QuotaProbe, QuotaSnapshot,
    UpstreamTransport, PLUGIN_API_VERSION,
};
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MANIFEST_TIMEOUT: Duration = Duration::from_secs(5);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_PLANE_TIMEOUT: Duration = Duration::from_secs(10);
const DATA_PLANE_TTFB_TIMEOUT: Duration = Duration::from_secs(30);
const DATA_PLANE_BUFFERED_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CONTROL_BODY_BYTES: usize = 256 * 1024;
const MAX_BUFFERED_INVOKE_BYTES: usize = 16 * 1024 * 1024;

const FORBIDDEN_PLUGIN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "proxy-connection",
    "proxy-authorization",
    "te",
    "trailer",
    "set-cookie",
];

fn validate_plugin_headers(headers: &[(String, String)], context: &str) -> PluginResult<()> {
    for (k, v) in headers {
        let name = k.trim();
        let parsed_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            PluginError::SecurityRejected(format!("{context} returned invalid HTTP header name"))
        })?;
        HeaderValue::from_str(v).map_err(|_| {
            PluginError::SecurityRejected(format!(
                "{context} returned invalid HTTP header value for '{}'",
                parsed_name.as_str()
            ))
        })?;
        if FORBIDDEN_PLUGIN_HEADERS
            .iter()
            .any(|h| h.eq_ignore_ascii_case(parsed_name.as_str()))
        {
            return Err(PluginError::SecurityRejected(format!(
                "{context} attempted to set forbidden header '{}'",
                parsed_name.as_str()
            )));
        }
    }
    Ok(())
}

/// Validated sidecar URL plus whether it targets a remote (non-loopback) host.
pub struct ValidatedSidecarEndpoint {
    pub url: url::Url,
    pub is_remote: bool,
}

/// Validate a sidecar endpoint URL against loopback confinement (or remote HTTPS + SSRF guard).
pub async fn validate_sidecar_endpoint(raw: &str) -> PluginResult<ValidatedSidecarEndpoint> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return Err(PluginError::SecurityRejected(
            "sidecar endpoint must be a non-empty URL (<= 1024 chars)".into(),
        ));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| PluginError::InvalidManifest(format!("invalid sidecar URL: {e}")))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(PluginError::SecurityRejected(format!(
                "unsupported sidecar scheme '{other}'; expected http or https"
            )));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PluginError::SecurityRejected(
            "sidecar endpoint must not embed URL userinfo credentials".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(PluginError::SecurityRejected(
            "sidecar endpoint must not contain query or fragment".into(),
        ));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| PluginError::InvalidManifest("sidecar endpoint missing host".into()))?;
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = host_unbracketed.eq_ignore_ascii_case("localhost")
        || host_unbracketed
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);

    if !is_loopback {
        let allow_remote = std::env::var("PONYLLM_PLUGIN_ALLOW_REMOTE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if !allow_remote {
            return Err(PluginError::SecurityRejected(format!(
                "external sidecar endpoint '{host}' must be loopback (127.0.0.1 / ::1 / localhost) unless PONYLLM_PLUGIN_ALLOW_REMOTE=1"
            )));
        }
        if parsed.scheme() != "https" {
            return Err(PluginError::SecurityRejected(
                "remote sidecar endpoints must use https to protect plugin credentials in transit"
                    .into(),
            ));
        }
        crate::egress::check_probe_url(trimmed)
            .await
            .map_err(PluginError::SecurityRejected)?;
    }

    Ok(ValidatedSidecarEndpoint {
        url: parsed,
        is_remote: !is_loopback,
    })
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> PluginResult<Bytes> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(PluginError::Transport(format!(
                "sidecar response exceeded limit ({len} > {max_bytes} bytes)"
            )));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| map_reqwest_err(e, CONTROL_PLANE_TIMEOUT, "sidecar read"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(PluginError::Transport(format!(
                "sidecar response exceeded limit ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

fn map_reqwest_err(err: reqwest::Error, timeout: Duration, context: &str) -> PluginError {
    if err.is_timeout() {
        PluginError::Timeout(timeout.as_millis() as u64)
    } else {
        tracing::warn!(context = context, error = %err, "external sidecar request failed");
        PluginError::Transport(format!("{context} request failed"))
    }
}

/// Out-of-process plugin adapter implementing all four `ponyllm-plugin-sdk` traits.
pub struct ExternalPluginAdapter {
    manifest: PluginManifest,
    base_url: String,
    is_remote: bool,
    shared_secret: Option<String>,
    client: reqwest::Client,
    consecutive_failures: AtomicU64,
    last_latency_ms: AtomicU64,
}

impl fmt::Debug for ExternalPluginAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalPluginAdapter")
            .field("id", &self.manifest.id)
            .field("base_url", &redact_url_for_display(&self.base_url))
            .field("is_remote", &self.is_remote)
            .field(
                "shared_secret",
                &self.shared_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "consecutive_failures",
                &self.consecutive_failures.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl ExternalPluginAdapter {
    /// Connect to an external sidecar endpoint, validate security boundaries,
    /// and fetch & verify its `/v1/manifest`.
    pub async fn connect(endpoint: &str, shared_secret: Option<String>) -> PluginResult<Self> {
        let validated = validate_sidecar_endpoint(endpoint).await?;
        let base_url = validated.url.as_str().trim_end_matches('/').to_string();

        if let Some(sec) = &shared_secret {
            HeaderValue::from_str(sec).map_err(|_| {
                PluginError::SecurityRejected(
                    "shared_secret contains forbidden HTTP header characters".into(),
                )
            })?;
        }

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .no_proxy()
            .build()
            .map_err(|_| PluginError::Internal("failed to build plugin HTTP client".into()))?;

        let mut req = client
            .get(format!("{base_url}/v1/manifest"))
            .timeout(MANIFEST_TIMEOUT);
        if let Some(sec) = &shared_secret {
            req = req.header("X-Ponyllm-Plugin-Secret", sec.as_str());
        }

        let resp = req
            .send()
            .await
            .map_err(|e| map_reqwest_err(e, MANIFEST_TIMEOUT, "sidecar manifest"))?;
        if !resp.status().is_success() {
            return Err(PluginError::Transport(format!(
                "sidecar /v1/manifest returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body = read_bounded_bytes(resp, MAX_CONTROL_BODY_BYTES).await?;
        let manifest: PluginManifest = serde_json::from_slice(&body)
            .map_err(|e| PluginError::InvalidManifest(format!("invalid manifest JSON: {e}")))?;

        if manifest.kind != PluginKind::ExternalSidecar {
            return Err(PluginError::InvalidManifest(format!(
                "sidecar '{}' must declare kind=external_sidecar",
                manifest.id
            )));
        }
        if !is_valid_plugin_id(&manifest.id) {
            return Err(PluginError::InvalidManifest(format!(
                "invalid sidecar plugin id '{}'",
                manifest.id
            )));
        }
        if !is_api_version_compatible(&manifest.api_version) {
            return Err(PluginError::IncompatibleApiVersion {
                actual: manifest.api_version.clone(),
                expected: format!("^{PLUGIN_API_VERSION}"),
            });
        }

        Ok(Self {
            manifest,
            base_url,
            is_remote: validated.is_remote,
            shared_secret,
            client,
            consecutive_failures: AtomicU64::new(0),
            last_latency_ms: AtomicU64::new(0),
        })
    }

    pub fn redacted_endpoint(&self) -> String {
        redact_url_for_display(&self.base_url)
    }

    pub fn consecutive_failures(&self) -> u64 {
        self.consecutive_failures.load(Ordering::Relaxed)
    }

    pub fn last_latency_ms(&self) -> u64 {
        self.last_latency_ms.load(Ordering::Relaxed)
    }

    async fn guard_remote_dns(&self) -> PluginResult<()> {
        if self.is_remote {
            crate::egress::check_probe_url(&self.base_url)
                .await
                .map_err(PluginError::SecurityRejected)?;
        }
        Ok(())
    }

    async fn post_control_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        payload: &Req,
    ) -> PluginResult<Resp> {
        self.guard_remote_dns().await?;
        let start = Instant::now();
        let mut req = self
            .client
            .post(format!("{}{}", self.base_url, path))
            .timeout(CONTROL_PLANE_TIMEOUT)
            .json(payload);
        if let Some(sec) = &self.shared_secret {
            req = req.header("X-Ponyllm-Plugin-Secret", sec.as_str());
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                return Err(map_reqwest_err(e, CONTROL_PLANE_TIMEOUT, path));
            }
        };
        let elapsed = start.elapsed().as_millis() as u64;
        self.last_latency_ms.store(elapsed, Ordering::Relaxed);

        if !resp.status().is_success() {
            self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
            return Err(PluginError::Transport(format!(
                "sidecar {} {path} returned HTTP {}",
                self.manifest.id,
                resp.status().as_u16()
            )));
        }
        let bytes = match read_bounded_bytes(resp, MAX_CONTROL_BODY_BYTES).await {
            Ok(b) => b,
            Err(e) => {
                self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };
        let parsed = serde_json::from_slice::<Resp>(&bytes).map_err(|e| {
            self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
            PluginError::Transport(format!("sidecar {} {path} invalid JSON: {e}", self.manifest.id))
        })?;
        self.consecutive_failures.store(0, Ordering::Relaxed);
        Ok(parsed)
    }
}

#[async_trait]
impl AuthProvider for ExternalPluginAdapter {
    async fn resolve_credential(&self, req: &AuthResolveRequest) -> PluginResult<AuthCredential> {
        let cred: AuthCredential = self.post_control_json("/v1/auth/resolve", req).await?;
        validate_plugin_headers(&cred.headers, "auth/resolve")?;
        Ok(cred)
    }
}

#[async_trait]
impl QuotaProbe for ExternalPluginAdapter {
    async fn probe_quota(
        &self,
        account_id: &str,
        credential: &AuthCredential,
        config: &serde_json::Value,
    ) -> PluginResult<QuotaSnapshot> {
        let payload = serde_json::json!({
            "account_id": account_id,
            "credential": credential,
            "config": config,
        });
        self.post_control_json("/v1/quota", &payload).await
    }
}

#[async_trait]
impl UpstreamTransport for ExternalPluginAdapter {
    async fn resolve_egress(&self, req: &EgressResolveRequest) -> PluginResult<EgressRoute> {
        if !self.manifest.has_capability(PluginCapability::EgressProxy) {
            return Ok(EgressRoute::default());
        }
        let route: EgressRoute = self.post_control_json("/v1/egress/resolve", req).await?;
        validate_plugin_headers(&route.extra_headers, "egress/resolve")?;

        // Enforce host SSRF egress policy (including async DNS resolution) on every
        // dynamic proxy or upstream URL returned by an untrusted sidecar.
        if let Some(proxy_url) = &route.proxy_url {
            crate::egress::check_proxy_url_fast(proxy_url)
                .map_err(PluginError::SecurityRejected)?;
            // For HTTP(S) proxy URLs, also enforce async DNS-resolving SSRF guard so
            // hostnames resolving to loopback/private/metadata IPs cannot bypass fast check.
            let lower = proxy_url.trim().to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                crate::egress::check_probe_url(proxy_url)
                    .await
                    .map_err(PluginError::SecurityRejected)?;
            } else if let Ok(parsed) = url::Url::parse(proxy_url.trim()) {
                // For socks5(h)://, normalize to http:// only for DNS/IP policy verification.
                if let Some(host) = parsed.host_str() {
                    let port = parsed.port().unwrap_or(1080);
                    let synthetic = format!("http://{host}:{port}/");
                    crate::egress::check_probe_url(&synthetic)
                        .await
                        .map_err(PluginError::SecurityRejected)?;
                }
            }
        }
        if let Some(target_url) = &route.upstream_url_override {
            if route.proxy_url.is_some() {
                crate::egress::check_data_plane_url_proxied(target_url)
                    .await
                    .map_err(|e| PluginError::SecurityRejected(e.reason))?;
            } else {
                crate::egress::check_data_plane_url(target_url)
                    .await
                    .map_err(|e| PluginError::SecurityRejected(e.reason))?;
            }
        }
        Ok(route)
    }

    async fn invoke(&self, req: InvokeRequest) -> PluginResult<InvokeResponse> {
        if !self.manifest.supports_data_plane
            || !self.manifest.has_capability(PluginCapability::DataPlaneInvoke)
        {
            return Err(PluginError::Unsupported(format!(
                "sidecar '{}' is control-plane only",
                self.manifest.id
            )));
        }
        self.guard_remote_dns().await?;

        let mut http_req = self
            .client
            .post(format!("{}/v1/invoke", self.base_url))
            .json(&req);
        if let Some(sec) = &self.shared_secret {
            http_req = http_req.header("X-Ponyllm-Plugin-Secret", sec.as_str());
        }
        if !req.stream {
            http_req = http_req.timeout(DATA_PLANE_BUFFERED_TIMEOUT);
        }

        // For streaming calls, apply a TTFB header timeout rather than a total-body
        // reqwest timeout so long-running healthy SSE generations are never killed mid-stream.
        let resp = if req.stream {
            match tokio::time::timeout(DATA_PLANE_TTFB_TIMEOUT, http_req.send()).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(map_reqwest_err(e, DATA_PLANE_TTFB_TIMEOUT, "sidecar invoke"));
                }
                Err(_) => {
                    self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                    return Err(PluginError::Timeout(
                        DATA_PLANE_TTFB_TIMEOUT.as_millis() as u64
                    ));
                }
            }
        } else {
            http_req.send().await.map_err(|e| {
                self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                map_reqwest_err(e, DATA_PLANE_BUFFERED_TIMEOUT, "sidecar invoke")
            })?
        };

        let status = resp.status().as_u16();
        if status >= 500 {
            self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
        } else {
            self.consecutive_failures.store(0, Ordering::Relaxed);
        }

        let mut resp_headers = Vec::new();
        for (k, v) in resp.headers() {
            if FORBIDDEN_PLUGIN_HEADERS
                .iter()
                .any(|h| h.eq_ignore_ascii_case(k.as_str()))
            {
                continue;
            }
            if let Ok(val) = v.to_str() {
                resp_headers.push((k.as_str().to_string(), val.to_string()));
            }
        }

        if req.stream {
            let stream = resp.bytes_stream().map(|item| {
                item.map_err(|e| {
                    tracing::warn!(error = %e, "sidecar SSE stream chunk error");
                    PluginError::Transport("sidecar stream interrupted".into())
                })
            });
            Ok(InvokeResponse {
                status,
                headers: resp_headers,
                body: InvokeBody::Stream(Box::pin(stream)),
            })
        } else {
            let bytes = read_bounded_bytes(resp, MAX_BUFFERED_INVOKE_BYTES).await?;
            Ok(InvokeResponse {
                status,
                headers: resp_headers,
                body: InvokeBody::Buffered(bytes),
            })
        }
    }
}

#[async_trait]
impl ProviderPlugin for ExternalPluginAdapter {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn auth(&self) -> Option<&dyn AuthProvider> {
        self.manifest
            .has_capability(PluginCapability::Auth)
            .then_some(self)
    }

    fn quota(&self) -> Option<&dyn QuotaProbe> {
        self.manifest
            .has_capability(PluginCapability::QuotaProbe)
            .then_some(self)
    }

    fn transport(&self) -> Option<&dyn UpstreamTransport> {
        (self.manifest.has_capability(PluginCapability::EgressProxy)
            || self.manifest.has_capability(PluginCapability::DataPlaneInvoke))
        .then_some(self)
    }

    async fn list_models(&self, config: &serde_json::Value) -> PluginResult<Vec<PluginModelEntry>> {
        if !self.manifest.has_capability(PluginCapability::ModelCatalog) {
            return Ok(Vec::new());
        }
        self.post_control_json("/v1/models", &serde_json::json!({ "config": config }))
            .await
    }

    async fn health(&self) -> PluginHealth {
        if let Err(e) = self.guard_remote_dns().await {
            return PluginHealth::unhealthy(e.to_string());
        }
        let start = Instant::now();
        let mut req = self
            .client
            .get(format!("{}/v1/health", self.base_url))
            .timeout(HEALTH_TIMEOUT);
        if let Some(sec) = &self.shared_secret {
            req = req.header("X-Ponyllm-Plugin-Secret", sec.as_str());
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let latency = start.elapsed().as_millis() as u64;
                self.last_latency_ms.store(latency, Ordering::Relaxed);
                match read_bounded_bytes(resp, MAX_CONTROL_BODY_BYTES).await {
                    Ok(bytes) if !bytes.is_empty() => {
                        match serde_json::from_slice::<PluginHealth>(&bytes) {
                            Ok(mut parsed) => {
                                if parsed.latency_ms.is_none() {
                                    parsed.latency_ms = Some(latency);
                                }
                                if parsed.status == ponyllm_plugin_sdk::PluginHealthStatus::Healthy
                                {
                                    self.consecutive_failures.store(0, Ordering::Relaxed);
                                } else {
                                    self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                                }
                                parsed
                            }
                            Err(_) => {
                                self.consecutive_failures.store(0, Ordering::Relaxed);
                                PluginHealth::healthy(Some(latency))
                            }
                        }
                    }
                    Ok(_) => {
                        self.consecutive_failures.store(0, Ordering::Relaxed);
                        PluginHealth::healthy(Some(latency))
                    }
                    Err(_) => {
                        self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                        PluginHealth::unhealthy("health response exceeded size limit")
                    }
                }
            }
            Ok(resp) => {
                self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                PluginHealth::unhealthy(format!("HTTP {}", resp.status().as_u16()))
            }
            Err(e) => {
                self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(plugin = %self.manifest.id, error = %e, "sidecar health probe failed");
                if e.is_timeout() {
                    PluginHealth::unhealthy("health probe timed out")
                } else {
                    PluginHealth::unhealthy("sidecar unreachable")
                }
            }
        }
    }
}
