use ponyllm_core::pool::{
    default_cached_price, default_input_price, default_output_price, BillingMode,
    ModelThinkingSpec, ModelTier, PricingConfig, PricingMode, PricingPeriod, RateLimits,
    UpstreamProtocol,
};
use ponyllm_protocol::common::ReasoningEffort;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelSpec {
    pub name: String,
    #[serde(default)]
    pub tier: ModelTier,
    /// Explicit routing preference for this model under this provider; mirrors
    /// `ModelConfig::priority` (larger = preferred first, `None` = 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    #[serde(default = "default_context_window")]
    pub context_window: String,
    #[serde(default = "default_max_output")]
    pub max_output: String,
    #[serde(default = "default_modalities")]
    pub input_types: Vec<String>,
    #[serde(default = "default_modalities")]
    pub output_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_mode: Option<BillingMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_mode: Option<PricingMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pricing_periods: Vec<PricingPeriod>,
    /// Cosmetic display name for consoles; routing always uses `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Default sampling temperature for this model (applied when the request omits it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Default nucleus sampling cutoff for this model (applied when the request omits it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    /// Native wire protocol of this model. `None` inherits the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<UpstreamProtocol>,
    /// Optional custom base_url override for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_default: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_max: Option<ReasoningEffort>,
    /// Optional custom mapping from standard ReasoningEffort to upstream wire string/value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_efforts: BTreeMap<String, String>,
    /// Optional outbound HTTP proxy override for this model (e.g. "http://127.0.0.1:8899", "direct", or "none").
    /// `None` inherits the provider default proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Optional total upstream timeout override for this model (seconds, 60~1800).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Optional short-window rate limits for this model (per-key RPM/TPM
    /// sliding-window budget + concurrency cap). Mirrors the disk-level
    /// `ModelConfig::rate_limits` on the runtime side so the executor can
    /// resolve effective limits without re-parsing the config file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimits>,
    /// Optional ordered model fallbacks when this model fails upstream or exhausts its providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    /// Optional RFC 3339 UTC expiration timestamp (`None` = never expires).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Optional lifecycle provenance/source note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_note: Option<String>,
}

impl ModelSpec {
    /// Returns true if this model's `expires_at` timestamp is at or before `now`.
    pub fn is_expired_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        ponyllm_config::is_expires_at_expired(self.expires_at.as_deref(), now)
    }

    /// Returns true if this model is currently expired.
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(chrono::Utc::now())
    }

    pub fn thinking_spec(&self) -> ModelThinkingSpec {
        let inferred = ModelThinkingSpec::infer_from_model_name(&self.name);
        let default_effort = self.thinking_default.unwrap_or(inferred.default_effort);
        let max_effort = self.thinking_max.unwrap_or(inferred.max_effort);
        let mut spec = ModelThinkingSpec::new(default_effort, max_effort);
        spec.thinking_efforts = self.thinking_efforts.clone();
        spec
    }
}

pub use ponyllm_config::{default_context_window, default_max_output, default_modalities};

impl Default for ModelSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            tier: ModelTier::Standard,
            priority: None,
            context_window: default_context_window(),
            max_output: default_max_output(),
            input_types: default_modalities(),
            output_types: default_modalities(),
            billing_mode: None,
            input_price: None,
            cached_price: None,
            output_price: None,
            pricing_mode: None,
            pricing_periods: Vec::new(),
            display_name: None,
            temperature: None,
            top_p: None,
            protocol: None,
            base_url: None,
            thinking_default: None,
            thinking_max: None,
            thinking_efforts: BTreeMap::new(),
            proxy: None,
            timeout_secs: None,
            rate_limits: None,
            fallbacks: Vec::new(),
            expires_at: None,
            lifecycle_note: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub base_url: String,
    pub default_model: String,
    #[serde(default = "default_strategy")]
    pub strategy: String,
    #[serde(default)]
    pub billing_mode: BillingMode,
    #[serde(default = "default_input_price")]
    pub input_price: f64,
    #[serde(default = "default_cached_price")]
    pub cached_price: f64,
    #[serde(default = "default_output_price")]
    pub output_price: f64,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub model_specs: Vec<ModelSpec>,
    /// Default native wire protocol for models of this provider.
    /// `None` keeps the legacy URL heuristic so old configs migrate with zero changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_protocol: Option<UpstreamProtocol>,
    /// Per-protocol endpoint base overrides. `None` entries derive from `base_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages_url: Option<String>,
    /// Optional explicit outbound HTTP proxy for this provider (e.g. "http://127.0.0.1:8899").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Optional total upstream timeout override for this provider (seconds, 60~1800).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Optional TTFB budget override in seconds for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_timeout_secs: Option<u64>,
    /// Optional provider-level default short-window rate limits, inherited by
    /// every model without its own override (runtime mirror of
    /// `ponyllm-config::ProviderSection::rate_limits`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimits>,
    /// Egress pool (contract `2026-10-07-egress-pool-contract`): runtime
    /// mirror of `ProviderSection::egress_pool`. Non-empty REPLACES the
    /// provider `proxy` semantics at the executor (per-attempt exit-IP
    /// rotation); empty = legacy single-proxy behavior (zero migration).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_pool: Vec<String>,
    /// Egress rotation strategy (`round_robin` default | `priority`), mirror
    /// of `ProviderSection::egress_strategy`. Only meaningful with a pool.
    #[serde(default = "default_egress_strategy")]
    pub egress_strategy: String,
    /// Optional provider-level upstream spend caps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spend_caps: Vec<ponyllm_core::SpendCapConfig>,
    /// Optional per-upstream-key spend caps (`key_id -> caps`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub key_spend_caps: HashMap<String, Vec<ponyllm_core::SpendCapConfig>>,
    /// Known upstream key IDs for this provider (used to detect when all keys are spend-capped).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub configured_key_ids: Vec<String>,
    /// Ordered backup base URLs for multi-base-URL transport failover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_base_urls: Vec<String>,
    /// Optional UNIX-second pause timestamp (`off_until`) with automatic wake-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_until: Option<i64>,
}

fn default_strategy() -> String {
    "priority".to_string()
}

fn default_egress_strategy() -> String {
    "round_robin".to_string()
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            default_model: String::new(),
            strategy: default_strategy(),
            billing_mode: BillingMode::default(),
            input_price: default_input_price(),
            cached_price: default_cached_price(),
            output_price: default_output_price(),
            models: Vec::new(),
            model_specs: Vec::new(),
            default_protocol: None,
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            rate_limits: None,
            egress_pool: Vec::new(),
            egress_strategy: default_egress_strategy(),
            spend_caps: Vec::new(),
            key_spend_caps: HashMap::new(),
            configured_key_ids: Vec::new(),
            fallback_base_urls: Vec::new(),
            off_until: None,
        }
    }
}

impl ProviderConfig {
    pub fn pricing(&self) -> PricingConfig {
        PricingConfig {
            mode: PricingMode::Uniform,
            input_price: self.input_price,
            cached_price: self.cached_price,
            output_price: self.output_price,
            pricing_periods: Vec::new(),
        }
    }

    pub fn is_free(&self) -> bool {
        self.pricing().is_free()
    }

    pub fn get_model_pricing(&self, model_name: &str) -> PricingConfig {
        let default_pricing = self.pricing();
        if let Some(spec) = self.model_specs.iter().find(|m| m.name == model_name) {
            let in_p = spec.input_price.unwrap_or(default_pricing.input_price);
            let out_p = spec.output_price.unwrap_or(default_pricing.output_price);
            let ca_p = if let Some(custom_cached) = spec.cached_price {
                custom_cached
            } else if in_p < 1e-6 {
                0.0
            } else if spec.input_price.is_some() {
                // 模型单独指定了 input_price，按 Provider 缓存折扣比缩放，严格保证 cached_price <= input_price
                let ratio = if default_pricing.input_price > 1e-6 {
                    (default_pricing.cached_price / default_pricing.input_price).clamp(0.0, 1.0)
                } else {
                    0.5
                };
                (in_p * ratio).min(in_p)
            } else {
                default_pricing.cached_price.min(in_p)
            };

            let mode = spec.pricing_mode.unwrap_or(PricingMode::Uniform);
            let periods = spec.pricing_periods.clone();

            PricingConfig {
                mode,
                input_price: in_p,
                cached_price: ca_p,
                output_price: out_p,
                pricing_periods: periods,
            }
        } else {
            default_pricing
        }
    }

    pub fn get_model_billing_mode(&self, model_name: &str) -> BillingMode {
        self.model_specs
            .iter()
            .find(|m| m.name == model_name)
            .and_then(|m| m.billing_mode)
            .unwrap_or(self.billing_mode)
    }

    pub fn get_model_spec(&self, model_name: &str) -> ModelSpec {
        if let Some(spec) = self.model_specs.iter().find(|m| m.name == model_name) {
            return spec.clone();
        }
        ModelSpec {
            name: model_name.to_string(),
            tier: ModelTier::Standard,
            priority: None,
            context_window: default_context_window(),
            max_output: default_max_output(),
            input_types: default_modalities(),
            output_types: default_modalities(),
            billing_mode: None,
            input_price: None,
            cached_price: None,
            output_price: None,
            pricing_mode: None,
            pricing_periods: Vec::new(),
            display_name: None,
            temperature: None,
            top_p: None,
            protocol: None,
            base_url: None,
            thinking_default: None,
            thinking_max: None,
            thinking_efforts: BTreeMap::new(),
            proxy: None,
            timeout_secs: None,
            rate_limits: None,
            fallbacks: Vec::new(),
            expires_at: None,
            lifecycle_note: None,
        }
    }

    /// Effective short-window rate limits for a model: model-level override
    /// merged field-by-field over the provider-level default (runtime mirror
    /// of `ponyllm-config::ProviderSection::effective_rate_limits`). `None`
    /// when neither is configured (unlimited).
    pub fn effective_rate_limits(&self, model_name: &str) -> Option<RateLimits> {
        let model_limits = self
            .model_specs
            .iter()
            .find(|m| m.name == model_name)
            .and_then(|m| m.rate_limits);
        RateLimits::resolve(self.rate_limits.as_ref(), model_limits.as_ref())
    }

    /// Effective egress pool for this provider (contract
    /// `2026-10-07-egress-pool-contract`): non-empty pool (trimmed entries in
    /// order) REPLACES the `proxy` semantics; `None` when no pool is
    /// configured, signalling the legacy single-proxy path (zero migration).
    pub fn effective_egress_pool(&self) -> Option<Vec<String>> {
        if self.egress_pool.is_empty() {
            None
        } else {
            Some(
                self.egress_pool
                    .iter()
                    .map(|e| e.trim().to_string())
                    .collect(),
            )
        }
    }

    /// Resolves the effective proxy configuration for a model under this provider.
    ///
    /// - If the model specifies `proxy`:
    ///   - `"direct"`, `"none"`, or empty => `EffectiveProxy::Direct` (forces direct connection).
    ///   - custom URL => `EffectiveProxy::Custom(url)`.
    /// - If the model specifies `None` (inherit):
    ///   - If provider specifies `proxy`:
    ///     - `"direct"`, `"none"`, or empty => `EffectiveProxy::Direct`.
    ///     - custom URL => `EffectiveProxy::Custom(url)`.
    ///   - Otherwise => `EffectiveProxy::InheritGateway`.
    pub fn effective_proxy_for_model(&self, model_name: &str) -> EffectiveProxy<'_> {
        if let Some(spec) = self.model_specs.iter().find(|m| m.name == model_name) {
            if let Some(ref p) = spec.proxy {
                let trimmed = p.trim();
                if trimmed.eq_ignore_ascii_case("direct")
                    || trimmed.eq_ignore_ascii_case("none")
                    || trimmed.is_empty()
                {
                    return EffectiveProxy::Direct;
                }
                return EffectiveProxy::Custom(trimmed);
            }
        }
        if let Some(ref p) = self.proxy {
            let trimmed = p.trim();
            if trimmed.eq_ignore_ascii_case("direct")
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed.is_empty()
            {
                return EffectiveProxy::Direct;
            }
            return EffectiveProxy::Custom(trimmed);
        }

        // Defensive immunity: if no explicit proxy is configured, domestic or
        // private/LAN/Tailscale endpoints MUST default to Direct, preventing
        // accidental routing to pproxy or gateway fallback egress.
        let target_url = self
            .model_specs
            .iter()
            .find(|m| m.name == model_name)
            .and_then(|m| m.base_url.as_deref())
            .unwrap_or(&self.base_url);
        if is_domestic_or_private_upstream(target_url) {
            return EffectiveProxy::Direct;
        }

        EffectiveProxy::InheritGateway
    }

    /// Effective total upstream timeout for a model: model override >
    /// provider override > `None` (caller falls back to the gateway default).
    pub fn effective_timeout_secs_for_model(&self, model_name: &str) -> Option<u64> {
        if let Some(spec) = self.model_specs.iter().find(|m| m.name == model_name) {
            if let Some(t) = spec.timeout_secs {
                return Some(t);
            }
        }
        self.timeout_secs
    }

    /// Effective native protocol for a model: model override > provider default.
    /// Returns `None` when neither is configured so callers fall back to the
    /// legacy URL heuristic (zero-migration for old configs).
    pub fn native_protocol(&self, model_name: &str) -> Option<UpstreamProtocol> {
        if let Some(spec) = self.model_specs.iter().find(|m| m.name == model_name) {
            if let Some(p) = spec.protocol {
                return Some(p);
            }
        }
        self.default_protocol
    }

    /// Configured endpoint base for a protocol, if overridden.
    pub fn endpoint_base_for(&self, protocol: UpstreamProtocol) -> Option<&str> {
        match protocol {
            UpstreamProtocol::Chat => self.chat_url.as_deref(),
            UpstreamProtocol::Responses => self.responses_url.as_deref(),
            UpstreamProtocol::Anthropic => self.messages_url.as_deref(),
            UpstreamProtocol::Gemini => None,
            UpstreamProtocol::Antigravity => None,
            // Systemone 透传不走 per-protocol endpoint 覆盖,恒用 base_url +
            // `/systemone`(见 RoutedTarget::systemone_url);这里返回 None 让
            // with_endpoint 落到 base_url 兜底,仅保留编译穷举完整.
            UpstreamProtocol::Systemone => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveProxy<'a> {
    InheritGateway,
    Direct,
    Custom(&'a str),
}

pub use ponyllm_config::{default_request_body_limit, default_upstream_timeout_secs};

fn default_event_log_retention_days() -> u64 {
    7
}

fn default_event_log_max_bytes() -> u64 {
    512 * 1024 * 1024 // 512MB ring of hourly JSONL segments
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn default_web_dist_dir() -> String {
    "web/dist".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub bind_addr: String,
    pub api_key: String,
    pub providers: HashMap<String, ProviderConfig>,
    #[serde(default)]
    pub model_lifecycle: ponyllm_config::ModelLifecycleConfig,
    pub max_retries: usize,
    pub flight_recorder_capacity: usize,
    /// Total wall-clock budget for one upstream call, in seconds (default 1200 =
    /// 20 minutes). Long-thinking streams routinely exceed the legacy 120s
    /// budget; the gateway replaces it with TTFB + tail-stall detection.
    #[serde(default = "default_upstream_timeout_secs")]
    pub upstream_timeout_secs: u64,
    /// Optional TTFB budget in seconds for upstream calls. None resolves to 90s. Some(0) disables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_ttfb_timeout_secs: Option<u64>,
    /// Request-level wall-clock budget (seconds) for the pre-commit empty-STOP
    /// transparent retry phase. None resolves to 75s; Some(0) disables the
    /// bound (warning: can resurrect the downstream 300s idle-timeout incident).
    /// Note: Some(0) only disables the wall-clock gate — the tightened attempt
    /// budget (MIN=8 / PER_KEY=2 / CAP=12) and the Retry-After pacing on
    /// empty-STOP breaks still apply; this is not a full revert to pre-fix
    /// behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_stop_total_timeout_secs: Option<u64>,
    /// Global request-level pre-commit wall-clock budget in seconds.
    /// None falls back to 140s (or empty_stop_total_timeout_secs if aligned); Some(0) disables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_commit_total_timeout_secs: Option<u64>,
    #[serde(default = "default_request_body_limit")]
    pub request_body_limit: usize,
    /// Proactive performance alerting (`[alerts]`). Disabled by default:
    /// observability-only, opt-in. See `crate::alerts` and
    /// `TASK-2026-09-29-alerting-handover.md`.
    #[serde(default)]
    pub alerts: crate::alerts::AlertConfig,
    /// Hourly JSONL event-log directory. `None` (default) keeps events in the
    /// in-memory ring only; set to persist the single-append truth with rotation.
    #[serde(default)]
    pub event_log_dir: Option<String>,
    #[serde(default = "default_event_log_retention_days")]
    pub event_log_retention_days: u64,
    #[serde(default = "default_event_log_max_bytes")]
    pub event_log_max_bytes: u64,
    /// Optional default outbound HTTP proxy for upstream providers (e.g. "http://127.0.0.1:8899").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Whether to inherit system environment proxies (`http_proxy`/`https_proxy`).
    /// Defaults to `false` to isolate gateway from host terminal proxy pollution.
    #[serde(default)]
    pub use_system_proxy: bool,
    /// Whether `serve` mounts the web console (`web/dist`) under `/app/*`.
    /// Defaults to `true`; `--no-web` (or `web_enabled = false`) disables hosting
    /// while the gateway forwarding chain keeps running (WEB-01).
    #[serde(default = "default_true")]
    pub web_enabled: bool,
    /// Directory served as the web console SPA. Defaults to `web/dist`
    /// (relative to the serve working directory). Missing dir only warns (WEB-01).
    #[serde(default = "default_web_dist_dir")]
    pub web_dist_dir: String,
    /// Whether admin write operations (CUD and dial-test) are enabled (WEB-06).
    /// Defaults to `false` for security (fail-closed); set explicitly to
    /// `true` to allow web console management.
    #[serde(default = "default_false")]
    pub admin_write_enabled: bool,
    /// Telemetry snapshot file for dashboard persistence across restarts.
    /// `None` (default) derives `<config-dir>/telemetry-snapshot.json` in serve;
    /// empty string disables snapshot persistence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_snapshot_path: Option<String>,
    /// Auth compatibility mode (P0, task-20; contract `.agents/notes/auth-eval.md` §3.1).
    /// Canonical type lives in `ponyllm-config`; re-exported here for the
    /// runtime config. Old configs without the field deserialize to `dual`.
    #[serde(default = "default_auth_compat")]
    pub auth_compat: ponyllm_config::AuthCompat,
    /// Optional explicit gateway node identifier for `Via` loop protection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_id: Option<String>,
    /// Maximum allowed cascading gateway hops (`X-Pony-Hops`, default 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hops: Option<u32>,
    /// Scoped gateway keys (P1, task-21): verified by `auth::authenticate`
    /// (salted SHA-256, never plaintext). Empty = legacy single `api_key`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gateway_keys: Vec<ponyllm_config::GatewayKeyEntry>,
    /// Managed users (User management & quota governance).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<ponyllm_config::UserEntry>,
    /// Whether background auto-refresh & keepalive for Antigravity accounts is enabled.
    #[serde(default = "default_true")]
    pub antigravity_auto_refresh: bool,
    /// Background interval in seconds for Antigravity auto-refresh (default 86400 = 24h).
    #[serde(default = "default_antigravity_refresh_interval_secs")]
    pub antigravity_refresh_interval_secs: u64,
    /// Whether a quota-exhaustion failure on one provider may transparently fail
    /// over to another provider carrying the same model (legacy HA behavior).
    /// Default `false`: quota exhaustion surfaces `insufficient_quota` instead of
    /// silently consuming a second provider's quota. Transient faults
    /// (network / 5xx / TTFB / timeout) always keep cross-provider failover.
    #[serde(default)]
    pub cross_provider_quota_failover: bool,
    /// Explicit authentication mode (Phase-2 F1): `secured` default (fail-closed);
    /// `open` only via explicit opt-in. Canonical type in `ponyllm-config`.
    #[serde(default = "default_auth_mode")]
    pub auth_mode: ponyllm_config::AuthMode,
    /// F2 (VULN-01): failed-auth sliding window length in seconds.
    #[serde(default = "default_auth_fail_window_secs")]
    pub auth_fail_window_secs: u64,
    /// F2 (VULN-01): failed-auth budget per (client IP, key prefix) per window.
    #[serde(default = "default_auth_fail_limit")]
    pub auth_fail_limit: u32,
    /// F2 (VULN-01): base lockout seconds after the budget is exceeded.
    #[serde(default = "default_auth_lockout_secs")]
    pub auth_lockout_secs: u64,
    /// F4 (VULN-02): admin IP fence CIDRs (empty = fence disabled).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admin_ip_allowlist: Vec<String>,
    /// F3 (VULN-12): exact trusted proxy IPs for XFF hop skipping.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<String>,
    /// Phase-3 (VULN-05): HttpOnly cookie admin sessions (default false).
    #[serde(default = "default_admin_session_enabled")]
    pub admin_session_enabled: bool,
    /// Phase-3: session TTL seconds (default 28800 = 8h sliding).
    #[serde(default = "default_admin_session_ttl_secs")]
    pub admin_session_ttl_secs: u64,
    /// B002: Web user-plane switch (default off). When off, ALL `/api/user/**`
    /// routes — including `/api/user/login` — are hidden (404). Independent of
    /// `admin_write_enabled` (ADR `2026-10-09-web-user-jwt-and-token-system.md`).
    /// `PONYLLM_USER_TOKENS_ENABLED=1` env also enables at app build time.
    #[serde(default = "default_false")]
    pub user_tokens_enabled: bool,
    /// B002: optional JWT signing secret in config. `PONYLLM_JWT_SECRET` env
    /// wins at app build time. Startup guard fails closed when the plane is
    /// enabled with login-user entries but no secret is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwt_secret: Option<String>,
    /// Ordered list of candidate models for pure `auto` routing.
    #[serde(default = "ponyllm_config::default_auto_models")]
    pub auto_models: Vec<String>,
    /// Explicit aggregate models: a client-visible virtual name backed by an
    /// ordered `provider/model` chain. Declared order IS execution order (no
    /// price/latency re-sort), and a failed entry cools down for its
    /// `cooldown_secs` before re-entering the chain at the same position.
    /// Empty = dormant; legacy configs deserialize unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aggregate_models: Vec<ponyllm_config::AggregateModelSpec>,
    #[serde(default)]
    pub retry_codes: Vec<u16>,
    #[serde(default)]
    pub pass_codes: Vec<u16>,
    #[serde(default)]
    pub provider_retry_policies: HashMap<String, ponyllm_core::executor::RetryPolicyConfig>,
    #[serde(default)]
    pub patience_secs: u64,
    /// Declarative data-plane middlewares (`[[gateway.middlewares]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub middlewares: Vec<ponyllm_core::MiddlewareEntryConfig>,
    /// Bidirectional outbound prompt masking & streaming restoration (`[gateway.masking]`).
    #[serde(default, skip_serializing_if = "ponyllm_core::MaskingConfig::is_default")]
    pub masking: ponyllm_core::MaskingConfig,
    /// Declarative nested routing groups (`[[gateway.routing_groups]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_groups: Vec<ponyllm_core::RoutingGroupSpec>,
    /// System One intent-classification routing (`[gateway.intent_routing]`).
    #[serde(default, skip_serializing_if = "ponyllm_core::IntentRoutingConfig::is_default")]
    pub intent_routing: ponyllm_core::IntentRoutingConfig,
    /// Responses API upstream WebSocket persistent pool (`[gateway.responses_ws]`).
    #[serde(default, skip_serializing_if = "ponyllm_core::ResponsesWsConfig::is_default")]
    pub responses_ws: ponyllm_core::ResponsesWsConfig,
    /// Standard OpenTelemetry (OTLP/HTTP JSON) async batched trace exporter (`[gateway.otlp]`).
    #[serde(default, skip_serializing_if = "ponyllm_core::OtlpConfig::is_default")]
    pub otlp: ponyllm_core::OtlpConfig,
    /// Vision side-model fallback bridge (`[gateway.vision_bridge]`).
    #[serde(default, skip_serializing_if = "ponyllm_core::VisionBridgeConfig::is_default")]
    pub vision_bridge: ponyllm_core::VisionBridgeConfig,
}

fn default_admin_session_enabled() -> bool {
    false
}

fn default_admin_session_ttl_secs() -> u64 {
    28800
}

fn default_auth_mode() -> ponyllm_config::AuthMode {
    ponyllm_config::AuthMode::Secured
}

fn default_auth_fail_window_secs() -> u64 {
    60
}

fn default_auth_fail_limit() -> u32 {
    30
}

fn default_auth_lockout_secs() -> u64 {
    900
}

fn default_antigravity_refresh_interval_secs() -> u64 {
    // 15 minutes: the family-quota verdict ledger (real upstream 429 writebacks
    // only; ADR
    // 2026-10-04-antigravity-group-quota-aware-scheduling) is only as fresh as
    // the keepalive refresh rhythm. The old 24h default let a weekly bucket
    // exhaust and stay invisible to 429 semantics for a full day — every request
    // in that window burned one upstream 429 before the pool cooled. ~40
    // probes/hour across a 10-key pool is negligible egress cost.
    900
}

fn default_auth_compat() -> ponyllm_config::AuthCompat {
    ponyllm_config::AuthCompat::Dual
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080".to_string(),
            api_key: String::new(),
            providers: HashMap::new(),
            model_lifecycle: ponyllm_config::ModelLifecycleConfig::default(),
            max_retries: 3,
            flight_recorder_capacity: 100,
            upstream_timeout_secs: default_upstream_timeout_secs(),
            upstream_ttfb_timeout_secs: None,
            empty_stop_total_timeout_secs: None,
            pre_commit_total_timeout_secs: None,
            request_body_limit: default_request_body_limit(),
            alerts: crate::alerts::AlertConfig::default(),
            event_log_dir: None,
            event_log_retention_days: default_event_log_retention_days(),
            event_log_max_bytes: default_event_log_max_bytes(),
            proxy: None,
            use_system_proxy: false,
            web_enabled: true,
            web_dist_dir: default_web_dist_dir(),
            admin_write_enabled: false,
            telemetry_snapshot_path: None,
            auth_compat: default_auth_compat(),
            gateway_id: None,
            max_hops: None,
            middlewares: Vec::new(),
            masking: ponyllm_core::MaskingConfig::default(),
            routing_groups: Vec::new(),
            intent_routing: ponyllm_core::IntentRoutingConfig::default(),
            responses_ws: ponyllm_core::ResponsesWsConfig::default(),
            otlp: ponyllm_core::OtlpConfig::default(),
            vision_bridge: ponyllm_core::VisionBridgeConfig::default(),
            gateway_keys: Vec::new(),
            users: Vec::new(),
            antigravity_auto_refresh: true,
            antigravity_refresh_interval_secs: default_antigravity_refresh_interval_secs(),
            cross_provider_quota_failover: false,
            auth_mode: default_auth_mode(),
            auth_fail_window_secs: default_auth_fail_window_secs(),
            auth_fail_limit: default_auth_fail_limit(),
            auth_lockout_secs: default_auth_lockout_secs(),
            admin_ip_allowlist: Vec::new(),
            trusted_proxies: Vec::new(),
            admin_session_enabled: default_admin_session_enabled(),
            admin_session_ttl_secs: default_admin_session_ttl_secs(),
            user_tokens_enabled: default_false(),
            jwt_secret: None,
            auto_models: ponyllm_config::default_auto_models(),
            aggregate_models: Vec::new(),
            retry_codes: Vec::new(),
            pass_codes: Vec::new(),
            provider_retry_policies: HashMap::new(),
            patience_secs: 0,
        }
    }
}

impl GatewayConfig {
    /// Resolves the effective retry/passthrough policy for a given provider
    /// by merging per-provider overrides over global `[gateway]` defaults.
    pub fn effective_retry_policy(
        &self,
        provider_name: &str,
    ) -> ponyllm_core::executor::RetryPolicyConfig {
        ponyllm_core::executor::RetryPolicyConfig::merged_with_global(
            self.provider_retry_policies.get(provider_name),
            &self.retry_codes,
            &self.pass_codes,
        )
    }

    /// Resolves the effective TTFB timeout for a given provider.
    /// Priority:
    /// 1. Provider-level `ttfb_timeout_secs`: Some(0) => None (disabled), Some(s) => Some(s)
    /// 2. Gateway-level `upstream_ttfb_timeout_secs`: Some(0) => None (disabled), Some(s) => Some(s)
    /// 3. Global default: 90 seconds (Some(Duration::from_secs(90)))
    pub fn effective_ttfb_timeout(&self, provider_name: &str) -> Option<std::time::Duration> {
        if let Some(prov) = self.providers.get(provider_name) {
            if let Some(secs) = prov.ttfb_timeout_secs {
                return if secs == 0 {
                    None
                } else {
                    Some(std::time::Duration::from_secs(secs))
                };
            }
        }
        if let Some(secs) = self.upstream_ttfb_timeout_secs {
            if secs == 0 {
                None
            } else {
                Some(std::time::Duration::from_secs(secs))
            }
        } else {
            Some(ponyllm_core::DEFAULT_UPSTREAM_TTFB_TIMEOUT)
        }
    }

    /// Effective request-level pre-commit empty-STOP retry wall-clock budget:
    /// `Some(0)` disables the bound (=> None), `Some(s)` resolves to `s`, and
    /// `None` (gateway unset) falls back to the 75s default
    /// (`crate::streaming::MAX_EMPTY_STOP_TOTAL_DURATION`).
    pub fn effective_empty_stop_timeout(&self) -> Option<std::time::Duration> {
        match self.empty_stop_total_timeout_secs {
            Some(0) => None,
            Some(secs) => Some(std::time::Duration::from_secs(secs)),
            None => Some(crate::streaming::MAX_EMPTY_STOP_TOTAL_DURATION),
        }
    }

    /// Effective request-level pre-commit global wall-clock budget:
    /// `Some(0)` disables the bound (=> None), `Some(s)` resolves to `s`, and
    /// `None` falls back to `empty_stop_total_timeout_secs` or default (75s).
    pub fn effective_pre_commit_timeout(&self) -> Option<std::time::Duration> {
        match self.pre_commit_total_timeout_secs {
            Some(0) => None,
            Some(secs) => Some(std::time::Duration::from_secs(secs)),
            None => self.effective_empty_stop_timeout(),
        }
    }

    /// Same-source effective proxy URL used by BOTH the upstream HTTP client
    /// (`AppState::http_client_for_target`) and the data-plane egress guard
    /// (`AppState::data_plane_egress_guard_for_target`): model-level proxy >
    /// provider-level proxy > gateway default (`InheritGateway`).
    /// `"direct"`/`"none"`/empty resolve to `None` (direct connection).
    /// Returns the trimmed URL so the two consumers can never drift apart.
    pub fn effective_proxy_url_for(&self, provider_name: &str, model_name: &str) -> Option<String> {
        let effective = self
            .providers
            .get(provider_name)
            .map(|p| p.effective_proxy_for_model(model_name))
            .unwrap_or(EffectiveProxy::InheritGateway);
        match effective {
            EffectiveProxy::InheritGateway => self
                .proxy
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
            EffectiveProxy::Direct => None,
            EffectiveProxy::Custom(url) => {
                let trimmed = url.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
        }
    }

    /// Effective egress pool for a provider (contract
    /// `2026-10-07-egress-pool-contract`): `Some(entries)` when the provider
    /// configured a non-empty pool (which REPLACES its `proxy` semantics at
    /// the executor); `None` = fall back to the legacy `proxy` resolution
    /// (`effective_proxy_url_for`). `model_name` is reserved for future
    /// model-level overrides; today the pool is provider-scoped.
    pub fn effective_egress_pool_for(
        &self,
        provider_name: &str,
        _model_name: &str,
    ) -> Option<Vec<String>> {
        self.providers
            .get(provider_name)
            .and_then(|p| p.effective_egress_pool())
    }
}

/// Helper to robustly extract hostname/IP from a URL string without requiring
/// a heavy full URI parser. Strips scheme, credentials, port, and trailing paths.
pub fn extract_host_from_url(raw: &str) -> Option<&str> {
    let s = raw.trim();
    let after_scheme = if let Some(idx) = s.find("://") {
        &s[idx + 3..]
    } else {
        s
    };
    // Strip userinfo if present: user:pass@host:port
    let host_and_rest = if let Some(at_idx) = after_scheme.find('@') {
        let slash_idx = after_scheme.find('/');
        if slash_idx.map(|si| at_idx < si).unwrap_or(true) {
            &after_scheme[at_idx + 1..]
        } else {
            after_scheme
        }
    } else {
        after_scheme
    };

    // Cut off path/query/fragment: find first '/', '?', '#'
    let host_port = host_and_rest
        .split(&['/', '?', '#'][..])
        .next()
        .unwrap_or(host_and_rest)
        .trim();

    if host_port.is_empty() {
        return None;
    }

    // Handle IPv6 literal [::1]:8080
    if host_port.starts_with('[') {
        if let Some(close_bracket) = host_port.find(']') {
            return Some(&host_port[1..close_bracket]);
        }
    }

    // Strip port for standard hostname/IPv4
    let host = host_port.split(':').next().unwrap_or(host_port).trim();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Determines if an upstream URL belongs to a domestic (China) endpoint or a
/// private/LAN/Tailscale network. Such upstreams must never accidentally inherit
/// the gateway's global egress proxy (e.g. pproxy) because doing so triggers
/// idle timeout disconnections during long streaming and violates network topology.
pub fn is_domestic_or_private_upstream(raw_url: &str) -> bool {
    let host = match extract_host_from_url(raw_url) {
        Some(h) if !h.is_empty() => h.to_ascii_lowercase(),
        _ => return false,
    };

    // 1. Literal IP addresses (IPv4 & IPv6)
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                let octets = v4.octets();
                // Loopback (127.0.0.0/8)
                if v4.is_loopback() {
                    return true;
                }
                // Private RFC 1918 (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16)
                if octets[0] == 10
                    || (octets[0] == 172 && (16..=31).contains(&octets[1]))
                    || (octets[0] == 192 && octets[1] == 168)
                {
                    return true;
                }
                // CGNAT / Tailscale (100.64.0.0/10)
                if octets[0] == 100 && (64..=127).contains(&octets[1]) {
                    return true;
                }
                // Link-local (169.254.0.0/16) or unspecified (0.0.0.0)
                if v4.is_link_local() || v4.is_unspecified() {
                    return true;
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_loopback() || v6.is_unspecified() {
                    return true;
                }
                let seg = v6.segments();
                // ULA (fc00::/7)
                if (seg[0] & 0xfe00) == 0xfc00 {
                    return true;
                }
                // Link-local (fe80::/10)
                if (seg[0] & 0xffc0) == 0xfe80 {
                    return true;
                }
            }
        }
    }

    // 2. Local/Internal Hostnames (single-label names like 'workbuddy-host', 'localhost', etc.)
    if !host.contains('.') || host == "localhost" {
        return true;
    }
    if host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || host.ends_with(".cluster.local")
        || host.ends_with(".svc")
    {
        return true;
    }

    // 3. Domestic China TLDs (.cn, .com.cn, .net.cn, .org.cn, etc.)
    if host == "cn" || host.ends_with(".cn") {
        return true;
    }

    // 4. Known domestic AI platform / cloud domains (regardless of TLD)
    const DOMESTIC_DOMAINS: &[&str] = &[
        "deepseek.com",
        "sensenova.cn",
        "aliyun.com",
        "aliyuncs.com",
        "baidubce.com",
        "baidu.com",
        "volces.com",
        "volcengine.com",
        "moonshot.cn",
        "zhipuai.cn",
        "bigmodel.cn",
        "minimax.chat",
        "minimaxi.com",
        "stepfun.com",
        "01.ai",
        "lingyiwanwu.com",
        "xfyun.cn",
        "xf-yun.com",
        "tencent.com",
        "tencentcloudapi.com",
        "siliconflow.cn",
        "siliconflow.com",
        "psydo.top",
    ];

    for domain in DOMESTIC_DOMAINS {
        if host == *domain || host.ends_with(&format!(".{domain}")) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gateway_config_effective_ttfb_timeout() {
        let mut cfg = GatewayConfig::default();
        let mut prov_default = ProviderConfig::default();
        prov_default.base_url = "https://api.example.com".to_string();
        cfg.providers
            .insert("default_prov".to_string(), prov_default);

        let mut prov_custom = ProviderConfig::default();
        prov_custom.ttfb_timeout_secs = Some(120);
        cfg.providers.insert("custom_prov".to_string(), prov_custom);

        let mut prov_disabled = ProviderConfig::default();
        prov_disabled.ttfb_timeout_secs = Some(0);
        cfg.providers
            .insert("disabled_prov".to_string(), prov_disabled);

        let mut prov_tight = ProviderConfig::default();
        prov_tight.ttfb_timeout_secs = Some(10);
        cfg.providers.insert("tight_prov".to_string(), prov_tight);

        // 1. Default fallback is 90s
        assert_eq!(
            cfg.effective_ttfb_timeout("default_prov"),
            Some(ponyllm_core::DEFAULT_UPSTREAM_TTFB_TIMEOUT)
        );
        // Provider not explicitly in config also falls back to gateway default (90s)
        assert_eq!(
            cfg.effective_ttfb_timeout("unknown_prov"),
            Some(ponyllm_core::DEFAULT_UPSTREAM_TTFB_TIMEOUT)
        );

        // 2. Provider override (120s)
        assert_eq!(
            cfg.effective_ttfb_timeout("custom_prov"),
            Some(std::time::Duration::from_secs(120))
        );

        // 3. Provider override to 0 (disabled)
        assert_eq!(cfg.effective_ttfb_timeout("disabled_prov"), None);

        // 4. Gateway override (45s)
        cfg.upstream_ttfb_timeout_secs = Some(45);
        assert_eq!(
            cfg.effective_ttfb_timeout("default_prov"),
            Some(std::time::Duration::from_secs(45))
        );
        // Custom provider (120s) still overrides gateway (45s)
        assert_eq!(
            cfg.effective_ttfb_timeout("custom_prov"),
            Some(std::time::Duration::from_secs(120))
        );
        // Provider=0 still overrides gateway
        assert_eq!(cfg.effective_ttfb_timeout("disabled_prov"), None);

        // 5. Tight provider (10s) overrides gateway (60s)
        cfg.upstream_ttfb_timeout_secs = Some(60);
        assert_eq!(
            cfg.effective_ttfb_timeout("tight_prov"),
            Some(std::time::Duration::from_secs(10))
        );

        // 6. Gateway disabled (0)
        cfg.upstream_ttfb_timeout_secs = Some(0);
        assert_eq!(cfg.effective_ttfb_timeout("default_prov"), None);
        assert_eq!(
            cfg.effective_ttfb_timeout("custom_prov"),
            Some(std::time::Duration::from_secs(120))
        );
        assert_eq!(cfg.effective_ttfb_timeout("disabled_prov"), None);
    }

    #[test]
    fn test_is_domestic_or_private_upstream_classification() {
        // Private / LAN / Tailscale
        assert!(is_domestic_or_private_upstream("http://100.95.193.103:3425/v1"));
        assert!(is_domestic_or_private_upstream("http://10.1.2.3:8080"));
        assert!(is_domestic_or_private_upstream("http://172.20.0.5/api"));
        assert!(is_domestic_or_private_upstream("http://192.168.1.1:80"));
        assert!(is_domestic_or_private_upstream("http://127.0.0.1:8899"));
        assert!(is_domestic_or_private_upstream("http://localhost:3000"));
        assert!(is_domestic_or_private_upstream("http://workbuddy-host:8788/v1"));
        assert!(is_domestic_or_private_upstream("http://api.service.internal/v1"));
        assert!(is_domestic_or_private_upstream("http://gateway.cluster.local/v1"));
        assert!(is_domestic_or_private_upstream("http://pproxy-host.ponyllm.svc:8899"));
        assert!(is_domestic_or_private_upstream("http://[::1]:8080/v1"));

        // Domestic China TLDs & Platforms
        assert!(is_domestic_or_private_upstream("https://token.sensenova.cn/v1"));
        assert!(is_domestic_or_private_upstream("https://api.deepseek.com"));
        assert!(is_domestic_or_private_upstream("https://dashscope.aliyuncs.com/compatible-mode/v1"));
        assert!(is_domestic_or_private_upstream("https://ark.cn-beijing.volces.com/api/v3"));
        assert!(is_domestic_or_private_upstream("https://api.moonshot.cn/v1"));
        assert!(is_domestic_or_private_upstream("https://open.bigmodel.cn/api/paas/v4"));
        assert!(is_domestic_or_private_upstream("https://api.minimax.chat/v1"));
        assert!(is_domestic_or_private_upstream("https://api.stepfun.com/v1"));
        assert!(is_domestic_or_private_upstream("https://api.lingyiwanwu.com/v1"));
        assert!(is_domestic_or_private_upstream("https://spark-api.xf-yun.com/v1"));
        assert!(is_domestic_or_private_upstream("https://api.siliconflow.cn/v1"));
        assert!(is_domestic_or_private_upstream("https://api.psydo.top/v1"));

        // Foreign Public Endpoints (should NOT be marked domestic/private)
        assert!(!is_domestic_or_private_upstream("https://api.openai.com/v1"));
        assert!(!is_domestic_or_private_upstream("https://api.anthropic.com/v1"));
        assert!(!is_domestic_or_private_upstream("https://generativelanguage.googleapis.com/v1beta"));
        assert!(!is_domestic_or_private_upstream("https://ai-gateway.vercel.sh/typesafe/v1"));
        assert!(!is_domestic_or_private_upstream("https://opencode.ai/zen/v1"));
    }
}
