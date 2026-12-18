//! Built-in Zen-Free IP-rotation egress plugin backed by `ponyllm_core::EgressPool`.

use crate::antigravity::parse_retry_after_secs;
use async_trait::async_trait;
use ponyllm_core::pool::egress::{EgressPool, EgressStrategy};
use ponyllm_plugin_sdk::{
    ConfigFieldType, ConfigTier, EgressResolveRequest, EgressRoute, PluginCapability,
    PluginConfigField, PluginError, PluginErrorClassification, PluginKind, PluginManifest,
    PluginResult, ProviderPlugin, UpstreamTransport, PLUGIN_API_VERSION,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub const ZEN_FREE_EGRESS_PLUGIN_ID: &str = "zen-free-egress";
const MAX_FALLBACK_PROXY_URLS: usize = 64;

fn is_allowed_proxy_url(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    let Some((scheme, rest)) = lower.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https" | "socks5" | "socks5h") && !rest.is_empty()
}

pub struct ZenFreeEgressPlugin {
    manifest: PluginManifest,
    pool: Option<Arc<EgressPool>>,
    rr_counter: AtomicUsize,
}

impl ZenFreeEgressPlugin {
    pub fn new(pool: Option<Arc<EgressPool>>) -> Self {
        Self {
            manifest: PluginManifest {
                id: ZEN_FREE_EGRESS_PLUGIN_ID.to_string(),
                display_name: "Zen-Free Exit Proxy Pool".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                api_version: PLUGIN_API_VERSION.to_string(),
                kind: PluginKind::Builtin,
                description: "Per-exit-IP rotation and independent 429 cooldowns for IP-metered free tiers.".to_string(),
                capabilities: vec![
                    PluginCapability::EgressProxy,
                    PluginCapability::ErrorClassifier,
                ],
                // Egress-only plugin: never claims a default wire protocol so it cannot
                // shadow standard-http in `PluginRegistry::find_by_protocol("chat")`.
                default_protocol: None,
                supports_data_plane: false,
                config_fields: vec![
                    PluginConfigField {
                        key: "strategy".into(),
                        title: "Exit Rotation Strategy".into(),
                        description: "How outbound proxy exits are selected".into(),
                        field_type: ConfigFieldType::String,
                        tier: ConfigTier::Warm,
                        required: false,
                        secret: false,
                        default: Some(serde_json::json!("round_robin")),
                        enum_values: vec!["round_robin".into(), "priority".into()],
                        min: None,
                        max: None,
                    },
                    PluginConfigField {
                        key: "proxy_urls".into(),
                        title: "Forward Proxy URLs".into(),
                        description: "List of http(s):// or socks5:// exit proxies".into(),
                        field_type: ConfigFieldType::StringList,
                        tier: ConfigTier::Cold,
                        required: false,
                        secret: false,
                        default: Some(serde_json::json!([])),
                        enum_values: vec![],
                        min: None,
                        max: None,
                    },
                ],
            },
            pool,
            rr_counter: AtomicUsize::new(0),
        }
    }
}

impl Default for ZenFreeEgressPlugin {
    fn default() -> Self {
        Self::new(None)
    }
}

#[async_trait]
impl UpstreamTransport for ZenFreeEgressPlugin {
    async fn resolve_egress(&self, req: &EgressResolveRequest) -> PluginResult<EgressRoute> {
        if let Some(pool) = &self.pool {
            let entry = pool
                .select_egress()
                .map_err(|e| PluginError::Transport(e.to_string()))?;
            return Ok(EgressRoute {
                proxy_url: entry.url.clone(),
                upstream_url_override: None,
                extra_headers: vec![],
                session_sticky_key: req.session_key.clone(),
                ttl_secs: None,
            });
        }

        // Stateless fallback using inline config `proxy_urls` when no live pool is attached.
        let mut urls: Vec<String> = Vec::new();
        if let Some(arr) = req.config.get("proxy_urls").and_then(|v| v.as_array()) {
            if arr.len() > MAX_FALLBACK_PROXY_URLS {
                return Err(PluginError::SecurityRejected(format!(
                    "proxy_urls exceeds maximum allowed entries ({MAX_FALLBACK_PROXY_URLS})"
                )));
            }
            for item in arr {
                let raw = item
                    .as_str()
                    .map(str::trim)
                    .ok_or_else(|| PluginError::Transport("proxy_urls entries must be strings".into()))?;
                if !is_allowed_proxy_url(raw) {
                    return Err(PluginError::SecurityRejected(
                        "proxy_url must use http(s):// or socks5(h):// without control characters"
                            .into(),
                    ));
                }
                urls.push(raw.to_string());
            }
        }

        if urls.is_empty() {
            return Ok(EgressRoute::default());
        }

        let strategy = req
            .config
            .get("strategy")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<EgressStrategy>().ok())
            .unwrap_or(EgressStrategy::RoundRobin);

        let idx = match strategy {
            EgressStrategy::Priority => 0,
            EgressStrategy::RoundRobin => {
                self.rr_counter.fetch_add(1, Ordering::Relaxed) % urls.len()
            }
        };
        let chosen = urls.swap_remove(idx);

        Ok(EgressRoute {
            proxy_url: Some(chosen),
            upstream_url_override: None,
            extra_headers: vec![],
            session_sticky_key: req.session_key.clone(),
            ttl_secs: None,
        })
    }

    fn classify_error(
        &self,
        status: u16,
        body: &str,
        headers: &[(String, String)],
    ) -> Option<PluginErrorClassification> {
        let lower = body.to_ascii_lowercase();
        let retry_after = parse_retry_after_secs(headers).or(Some(900));
        if status == 429
            && (lower.contains("freeusagelimiterror") || lower.contains("free usage limit"))
        {
            return Some(PluginErrorClassification::QuotaExhausted {
                retry_after_secs: retry_after,
            });
        }
        if status == 403
            && (lower.contains("freetiererror") || lower.contains("free tier"))
        {
            return Some(PluginErrorClassification::QuotaExhausted {
                retry_after_secs: retry_after,
            });
        }
        None
    }
}

#[async_trait]
impl ProviderPlugin for ZenFreeEgressPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn transport(&self) -> Option<&dyn UpstreamTransport> {
        Some(self)
    }
}
