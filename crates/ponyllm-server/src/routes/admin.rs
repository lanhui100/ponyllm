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

#[derive(Debug, Serialize, ToSchema)]
pub struct OverviewView {
    pub version: String,
    pub bind: String,
    pub auth_mode: String,
    pub providers: usize,
    pub keys: usize,
    pub keys_active: usize,
    pub hot_reload_ms: u64,
    pub admin_write_enabled: bool,
    pub config_version: u64,
    /// Auth compatibility mode (`legacy-only|dual|strict`). Surfaced so the
    /// console can warn before a `strict` switch locks out legacy-only clients.
    pub auth_compat: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProviderView {
    pub name: String,
    pub base_url: String,
    pub default_model: String,
    pub strategy: String,
    pub billing_mode: String,
    pub input_price: f64,
    pub cached_price: f64,
    pub output_price: f64,
    pub models: usize,
    pub default_protocol: Option<String>,
    pub chat_url: Option<String>,
    pub responses_url: Option<String>,
    pub messages_url: Option<String>,
    /// Provider-level default short-window rate limits, inherited by every
    /// model without its own override. `None` = no limit at provider level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<AdminRateLimits>,
    /// Optional TTFB budget override in seconds for this provider (0 = disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttfb_timeout_secs: Option<u64>,
    /// Egress pool (contract `2026-10-07-egress-pool-contract`): ordered exit
    /// shapes (`direct` or a proxy URL). Omitted/`null` = legacy single-`proxy`
    /// semantics. `Some([])` after a clear is serialized as `[]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_pool: Option<Vec<String>>,
    /// Egress rotation strategy: `round_robin` | `priority` (default round_robin).
    pub egress_strategy: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdminPricingMode {
    #[default]
    Uniform,
    PeakValley,
}

impl From<PricingMode> for AdminPricingMode {
    fn from(m: PricingMode) -> Self {
        match m {
            PricingMode::Uniform => AdminPricingMode::Uniform,
            PricingMode::PeakValley => AdminPricingMode::PeakValley,
        }
    }
}

impl From<AdminPricingMode> for PricingMode {
    fn from(m: AdminPricingMode) -> Self {
        match m {
            AdminPricingMode::Uniform => PricingMode::Uniform,
            AdminPricingMode::PeakValley => PricingMode::PeakValley,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, ToSchema)]
pub struct AdminPricingPeriod {
    #[serde(default)]
    pub name: String,
    pub start_time: String,
    pub end_time: String,
    pub input_price: f64,
    pub cached_price: f64,
    pub output_price: f64,
    #[serde(default)]
    pub include_weekends: bool,
}

impl From<PricingPeriod> for AdminPricingPeriod {
    fn from(p: PricingPeriod) -> Self {
        Self {
            name: p.name,
            start_time: p.start_time,
            end_time: p.end_time,
            input_price: p.input_price,
            cached_price: p.cached_price,
            output_price: p.output_price,
            include_weekends: p.include_weekends,
        }
    }
}

impl From<AdminPricingPeriod> for PricingPeriod {
    fn from(p: AdminPricingPeriod) -> Self {
        Self {
            name: p.name,
            start_time: p.start_time,
            end_time: p.end_time,
            input_price: p.input_price,
            cached_price: p.cached_price,
            output_price: p.output_price,
            include_weekends: p.include_weekends,
        }
    }
}

/// Admin wire form of the short-window account rate limits (ADR
/// `2026-09-30-unified-quota-metering-governance-kernel`).
///
/// Every field is optional. On a model, an absent field inherits the provider
/// default; on a provider, an absent field means "no limit" for that axis.
/// `rpm`/`tpm`/`concurrency` treat `0` identically to `None` (unlimited).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, ToSchema)]
pub struct AdminRateLimits {
    /// Max requests admitted per sliding window (`None`/`0` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u32>,
    /// Max tokens admitted per sliding window (`None`/`0` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpm: Option<u64>,
    /// Sliding window size in seconds (`None` = 60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    /// Max in-flight concurrent requests (`None`/`0` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    /// Whether cache-hit tokens count toward the TPM budget
    /// (`None` = `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_cached: Option<bool>,
}

impl From<RateLimits> for AdminRateLimits {
    fn from(r: RateLimits) -> Self {
        Self {
            rpm: r.rpm,
            tpm: r.tpm,
            window_secs: r.window_secs,
            concurrency: r.concurrency,
            count_cached: r.count_cached,
        }
    }
}

impl From<AdminRateLimits> for RateLimits {
    fn from(r: AdminRateLimits) -> Self {
        Self {
            rpm: r.rpm,
            tpm: r.tpm,
            window_secs: r.window_secs,
            concurrency: r.concurrency,
            count_cached: r.count_cached,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ModelView {
    pub provider: String,
    pub name: String,
    pub tier: String,
    pub context_window: String,
    #[serde(default)]
    pub input_types: Vec<String>,
    #[serde(default)]
    pub output_types: Vec<String>,
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Per-model outbound proxy override (`Some(url)` = this model dials
    /// through the proxy; `None` = direct / inherits the provider default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    pub thinking_default: String,
    pub thinking_max: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thinking_efforts: BTreeMap<String, String>,
    /// Model-level price overrides (`None` inherits the provider baseline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_mode: Option<AdminPricingMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pricing_periods: Vec<AdminPricingPeriod>,
    /// Model-level default sampling (`None` keeps the request value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Explicit routing preference for this model under this provider
    /// (larger = tried first among same-named models; `None` = no preference).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    /// Short-window account rate limits for this model (RPM/TPM sliding-window
    /// budget + concurrency cap). `None` = no model override; the model
    /// inherits the provider-level default. See [`AdminRateLimits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<AdminRateLimits>,
    /// Ordered model-level fallbacks (resolved by exact model name across
    /// providers). Echoed back so the console can show what was written — the
    /// write path accepted this field long before the read path exposed it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct KeyView {
    pub provider: String,
    pub id: String,
    pub masked_key: String,
    pub priority: u32,
    pub weight: u32,
    pub state: String,
    /// Seconds left in the current cooldown (only while `cooling_down`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_remaining_secs: Option<u64>,
    /// Wall-clock instant the key is expected to recover, RFC 3339 UTC. Lets
    /// the Web badge show the upstream-advertised quota reset verbatim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_reset_at: Option<String>,
    /// Why the key is cooling down, while it is: `rate_limit | quota | server
    /// | eligibility`. The web pool matrix keys off `eligibility` to render a
    /// long-frozen account in red instead of the soft mint-green cooling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_reason: Option<String>,
    /// Human-readable reason for a hard non-active state (upstream
    /// eligibility freeze / permanent disable), while applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Reason why the key was permanently disabled, if state is `disabled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ponyllm_core::pool::usage::KeyCapacityEstimate>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceStatusView {
    pub uptime_seconds: u64,
    pub bind: String,
    pub web_enabled: bool,
    pub admin_write_enabled: bool,
    pub config_version: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RotateView {
    pub new_token: String,
    pub rotated_at: String,
    pub config_version: u64,
}

// ---------- gateway credentials (task-27; contract `web-users-api.md`) ----------

/// Read-only projection of one scoped gateway credential.
///
/// Never contains the plaintext, the salt, or the hash — only the operator
/// identification fields (`prefix` + `last4`) plus lifecycle state.
#[derive(Debug, Serialize, ToSchema)]
pub struct GatewayKeyView {
    pub id: String,
    pub scope: String,
    pub prefix: String,
    pub last4: String,
    pub revoked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub config_version: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct IssueGatewayKeyPayload {
    pub id: String,
    pub scope: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub user_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UserView {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    pub used_tokens: u64,
    pub created_at: i64,
    pub config_version: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateUserPayload {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateUserPayload {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub allowed_models: Option<Vec<String>>,
    pub max_tokens: Option<u64>,
}

/// One-time issuance response: `api_key` is plaintext ONLY here (plus
/// `Cache-Control: no-store`); the server persists hash + salt + `last4`.
#[derive(Debug, Serialize, ToSchema)]
pub struct IssueGatewayKeyResponse {
    pub id: String,
    pub scope: String,
    pub api_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub config_version: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateProviderPayload {
    pub name: String,
    pub base_url: String,
    #[serde(default = "default_model_str")]
    pub default_model: String,
    #[serde(default = "default_strategy_str")]
    pub strategy: String,
    #[serde(default = "default_billing_mode_str")]
    pub billing_mode: String,
    #[serde(default)]
    pub input_price: f64,
    #[serde(default)]
    pub cached_price: f64,
    #[serde(default)]
    pub output_price: f64,
    #[serde(default)]
    pub default_protocol: Option<String>,
    #[serde(default)]
    pub chat_url: Option<String>,
    #[serde(default)]
    pub responses_url: Option<String>,
    #[serde(default)]
    pub messages_url: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    /// Optional total upstream timeout override (seconds, 60~1800).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Optional TTFB budget override in seconds for this provider (0 = disabled).
    #[serde(default)]
    pub ttfb_timeout_secs: Option<u64>,
    /// Provider-level default short-window rate limits inherited by models
    /// without their own override. `None` = no provider-level limit.
    #[serde(default)]
    pub rate_limits: Option<AdminRateLimits>,
    /// Egress pool entries (contract `2026-10-07-egress-pool-contract`):
    /// `direct`/`none`/empty = gateway node egress, otherwise a proxy URL.
    /// Empty/absent = legacy `proxy` semantics.
    #[serde(default)]
    pub egress_pool: Option<Vec<String>>,
    /// Egress rotation strategy: `round_robin` (default) | `priority`.
    #[serde(default)]
    pub egress_strategy: Option<String>,
}

fn default_model_str() -> String {
    "default".to_string()
}

/// Patch-field deserializer distinguishing an explicit JSON `null` from an
/// absent key: `Some(None)` = present-but-null (clears), `None` = absent
/// (leave untouched). Required because serde's default `Option<T>` handling
/// maps both missing and `null` to `None`, which cannot express "clear".
fn deserialize_optional_rate_limits<'de, D>(
    deserializer: D,
) -> Result<Option<Option<AdminRateLimits>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<AdminRateLimits>::deserialize(deserializer)?))
}
fn default_strategy_str() -> String {
    "priority".to_string()
}
fn default_billing_mode_str() -> String {
    "metered".to_string()
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateProviderPayload {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub strategy: Option<String>,
    #[serde(default)]
    pub default_protocol: Option<String>,
    #[serde(default)]
    pub chat_url: Option<String>,
    #[serde(default)]
    pub responses_url: Option<String>,
    #[serde(default)]
    pub messages_url: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    /// Optional total upstream timeout override (seconds, 60~1800).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Optional TTFB budget override in seconds for this provider (0 = disabled).
    #[serde(default)]
    pub ttfb_timeout_secs: Option<u64>,
    /// Provider-level default short-window rate limits. `Some(Some(..))`
    /// replaces the whole object; explicit `null` (`Some(None)`) clears the
    /// provider-level default back to unlimited; absent (`None`) leaves it
    /// untouched. All-`None` fields = unlimited for those axes.
    #[serde(default, deserialize_with = "deserialize_optional_rate_limits")]
    pub rate_limits: Option<Option<AdminRateLimits>>,
    /// Egress pool entries (contract `2026-10-07-egress-pool-contract`):
    /// explicit `[]` clears the pool and falls back to the single-`proxy`
    /// semantics; absent (`None`) leaves it untouched; entries are validated
    /// with the shared egress policy (400 `egress_blocked` on refusal).
    #[serde(default)]
    pub egress_pool: Option<Vec<String>>,
    /// Egress rotation strategy: `round_robin` (default) | `priority`.
    #[serde(default)]
    pub egress_strategy: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateModelPayload {
    pub provider: String,
    pub name: String,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub context_window: Option<String>,
    #[serde(default)]
    pub max_output: Option<String>,
    #[serde(default)]
    pub input_types: Option<Vec<String>>,
    #[serde(default)]
    pub output_types: Option<Vec<String>>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub thinking_default: Option<String>,
    #[serde(default)]
    pub thinking_max: Option<String>,
    #[serde(default)]
    pub thinking_efforts: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub proxy: Option<String>,
    /// Optional total upstream timeout override (seconds, 60~1800).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub input_price: Option<f64>,
    #[serde(default)]
    pub cached_price: Option<f64>,
    #[serde(default)]
    pub output_price: Option<f64>,
    #[serde(default)]
    pub pricing_mode: Option<AdminPricingMode>,
    #[serde(default)]
    pub pricing_periods: Option<Vec<AdminPricingPeriod>>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub display_name: Option<String>,
    /// Explicit routing preference for this model under this provider
    /// (larger = tried first among same-named models). `None` defaults to no
    /// preference (0), preserving pre-priority ordering.
    #[serde(default)]
    pub priority: Option<u32>,
    /// Short-window rate limits for this model (RPM/TPM budget + concurrency
    /// cap), overriding the provider default field-by-field. `None` = inherit
    /// provider default (or unlimited).
    #[serde(default)]
    pub rate_limits: Option<AdminRateLimits>,
    #[serde(default)]
    pub fallbacks: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateModelPayload {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub context_window: Option<String>,
    #[serde(default)]
    pub max_output: Option<String>,
    #[serde(default)]
    pub input_types: Option<Vec<String>>,
    #[serde(default)]
    pub output_types: Option<Vec<String>>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub thinking_default: Option<String>,
    #[serde(default)]
    pub thinking_max: Option<String>,
    #[serde(default)]
    pub thinking_efforts: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub proxy: Option<String>,
    /// Optional total upstream timeout override (seconds, 60~1800).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub input_price: Option<f64>,
    #[serde(default)]
    pub cached_price: Option<f64>,
    #[serde(default)]
    pub output_price: Option<f64>,
    #[serde(default)]
    pub pricing_mode: Option<AdminPricingMode>,
    #[serde(default)]
    pub pricing_periods: Option<Vec<AdminPricingPeriod>>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub display_name: Option<String>,
    /// Explicit routing preference for this model under this provider
    /// (larger = tried first among same-named models). `None` leaves the
    /// existing value untouched on update.
    #[serde(default)]
    pub priority: Option<u32>,
    /// Short-window rate limits for this model (`Some(Some(..))` replaces the
    /// whole object; explicit `null` (`Some(None)`) clears the model override
    /// back to "inherit provider default"; absent (`None`) leaves it
    /// untouched. All-`None` fields = unlimited for those axes, overriding any
    /// provider default).
    #[serde(default, deserialize_with = "deserialize_optional_rate_limits")]
    pub rate_limits: Option<Option<AdminRateLimits>>,
    #[serde(default)]
    pub fallbacks: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteModelQuery {
    pub provider: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateKeyPayload {
    pub provider: String,
    pub id: String,
    pub api_key: String,
    #[serde(default)]
    pub priority: Option<u32>,
    #[serde(default)]
    pub weight: Option<u32>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateKeyPayload {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub priority: Option<u32>,
    #[serde(default)]
    pub weight: Option<u32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CreateKeyResponse {
    pub provider: String,
    pub id: String,
    pub api_key: String,
    pub priority: u32,
    pub weight: u32,
    pub state: String,
    pub config_version: u64,
}

#[derive(Debug, Deserialize)]
pub struct DeleteKeyQuery {
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AntigravityQuotaItemView {
    pub model_id: String,
    pub remaining_fraction: f64,
    pub reset_time: Option<String>,
    pub reset_time_beijing: Option<String>,
    pub time_until_reset: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AntigravityQuotaBucketView {
    pub bucket_id: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: Option<String>,
    pub reset_time_beijing: Option<String>,
    pub time_until_reset: Option<String>,
    pub display_name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AntigravityQuotaGroupView {
    pub display_name: String,
    pub description: Option<String>,
    pub buckets: Vec<AntigravityQuotaBucketView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct KeyTestView {
    pub success: bool,
    pub latency_ms: u64,
    pub http_status: Option<u16>,
    pub error_code: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<Vec<AntigravityQuotaItemView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_groups: Option<Vec<AntigravityQuotaGroupView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ponyllm_core::pool::usage::KeyCapacityEstimate>,
}

/// Result of one admin model availability probe (WEB-06): the server dials
/// the model's provider with a real, minimal (1 token) chat-completion
/// request and reports the outcome. The web console calls this instead of
/// the data plane `/v1/chat/completions` (whose auth middleware rejects the
/// admin JWT — the 401 → logout regression).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelTestView {
    pub success: bool,
    pub latency_ms: u64,
    pub http_status: Option<u16>,
    pub error_code: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct QuotaKeyView {
    pub provider: String,
    pub key_id: String,
    pub state: String,
    /// Seconds left in the current cooldown (only while `cooling_down`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_remaining_secs: Option<u64>,
    /// Wall-clock instant the key is expected to recover, RFC 3339 UTC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_reset_at: Option<String>,
    /// Why the key is cooling down, while it is: `rate_limit | quota | server
    /// | eligibility` (values come from `CooldownReason::as_str`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_reason: Option<String>,
    /// Human-readable reason for a hard non-active state (upstream
    /// eligibility freeze / permanent disable), while applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Reason why the key was permanently disabled, if state is `disabled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Quota signal lineage (v2 §4, frozen wording): `buckets` (antigravity
    /// refresh hit) / `probe_only` (in-memory state+cooldown) / `unknown`.
    pub source: String,
    /// Whether the key may receive traffic now (`None` = unknown/probe path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedulable: Option<bool>,
    /// Antigravity per-model remaining fractions (refresh hit only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<Vec<AntigravityQuotaItemView>>,
    /// Antigravity 5h/weekly buckets (refresh hit only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_groups: Option<Vec<AntigravityQuotaGroupView>>,
    /// Measured rolling usage & inferred capacity metrics
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ponyllm_core::pool::usage::KeyCapacityEstimate>,
    /// True when the refresh probe failed and only memory state is served.
    #[serde(default)]
    pub stale: bool,
    /// Provider-level egress pool view (contract `2026-10-07-egress-pool-contract`,
    /// C7): one row per exit with live state / cooldown_reset_at. `null`/absent
    /// for pool-less providers (legacy proxy semantics).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<Vec<QuotaEgressView>>,
}

/// One egress entry row in the admin quota view (contract C7, frozen wire
/// keys): `index` = position in the pool, `entry` = `"direct"` or the raw
/// proxy URL, `state` = `"active" | "cooling"`, `cooldown_reset_at` = RFC 3339
/// while cooling.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct QuotaEgressView {
    pub index: u32,
    pub entry: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_reset_at: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct QuotaQuery {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub key_id: Option<String>,
    /// `true` = allow one Antigravity upstream quota probe per key
    /// (15s built-in timeout, egress-gated, failure is silent `stale`).
    /// Default `false` = pure in-memory, zero upstream calls.
    #[serde(default)]
    pub refresh: bool,
}

/// Read-only quota snapshot for agents (`GET /api/admin/quota`).
///
/// Default is pure in-memory (key state + cooldown from the live pools):
/// zero upstream calls, zero config writes. `refresh=true` additionally
/// probes Antigravity keys via the same egress-gated `fetch_quota` path as
/// the key dial-test; a probe failure degrades to `stale=true` memory state
/// instead of failing the request. Never emits key material.
#[utoipa::path(get, path = "/api/admin/quota", params(QuotaQuery), responses((status = 200, body = [QuotaKeyView])))]
pub async fn handle_admin_quota(
    State(state): State<Arc<AppState>>,
    Query(q): Query<QuotaQuery>,
) -> impl IntoResponse {
    Json(handle_admin_quota_inner(q, state).await).into_response()
}

async fn handle_admin_quota_inner(q: QuotaQuery, state: Arc<AppState>) -> Vec<QuotaKeyView> {
    // Snapshot pools + key states first: parking_lot guards are !Send and
    // must never be held across the refresh `.await` below.
    let snapshot: Vec<(
        String,
        Arc<ponyllm_core::pool::KeyPool>,
        Vec<(String, ponyllm_core::pool::KeyState)>,
    )> = {
        let pools = state.pools.read();
        let mut names: Vec<String> = pools.keys().cloned().collect();
        names.sort();
        if let Some(ref want) = q.provider {
            names.retain(|n| n == want);
        }
        let mut out = Vec::new();
        for provider in names {
            let Some(pool) = pools.get(&provider) else {
                continue;
            };
            let keys: Vec<(String, ponyllm_core::pool::KeyState)> = pool
                .list_keys()
                .into_iter()
                .filter(|(id, _, _, _)| q.key_id.as_ref().is_none_or(|want| id == want))
                .map(|(id, _, _, s)| (id, s))
                .collect();
            out.push((provider, pool.clone(), keys));
        }
        out
    };
    let mut views: Vec<QuotaKeyView> = Vec::new();
    for (provider, pool, keys) in snapshot {
        let is_agy =
            provider.eq_ignore_ascii_case("agy") || provider.eq_ignore_ascii_case("antigravity");
        for (id, key_state) in keys {
            let (cooldown_remaining, cooldown_reset_at) = pool.key_cooldown(&id);
            let state_name = key_state_name(key_state).to_string();
            let schedulable = match key_state {
                ponyllm_core::pool::KeyState::Active => Some(true),
                ponyllm_core::pool::KeyState::CoolingDown => Some(false),
                ponyllm_core::pool::KeyState::Disabled => Some(false),
            };
            let disabled_reason = if key_state == ponyllm_core::pool::KeyState::Disabled {
                pool.key_disabled_reason(&id)
            } else {
                None
            };
            let cooldown_reason = pool
                .key_cooldown_reason(&id)
                .map(|r| r.as_str().to_string());
            let error_message = pool.key_error_reason(&id);
            let mut view = QuotaKeyView {
                provider: provider.clone(),
                key_id: id.clone(),
                state: state_name,
                cooldown_remaining_secs: cooldown_remaining.map(|d| d.as_secs()),
                cooldown_reset_at: cooldown_reset_at
                    .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                cooldown_reason,
                error_message,
                disabled_reason,
                source: "probe_only".to_string(),
                schedulable,
                quota: None,
                quota_groups: None,
                usage: None,
                stale: false,
                egress: None,
            };
            // Egress view (contract C7): live per-exit state from the
            // provider's egress pool; absent for pool-less providers.
            if let Some(eg_pool) = state.egress_pools.read().get(&provider) {
                view.egress = Some(
                    eg_pool
                        .status()
                        .into_iter()
                        .map(|s| QuotaEgressView {
                            index: s.index as u32,
                            // Credentials redacted from the VIEW only; the
                            // executor keeps the raw URL for dialing
                            // (VIEW-CREDENTIAL-ECHO review).
                            entry: crate::egress::sanitize_egress_entry_for_view(&s.entry),
                            state: s.state.as_str().to_string(),
                            cooldown_reset_at: s
                                .cooldown_reset_at
                                .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                        })
                        .collect(),
                );
            }
            if q.refresh && is_agy {
                match refresh_agy_quota(&state, &provider, &id).await {
                    Some((items, groups, snapshot)) => {
                        view.source = "buckets".to_string();
                        view.quota = Some(items);
                        view.quota_groups = Some(groups);
                        // Probe bucket data is read-only metadata (ADR
                        // `2026-10-04-antigravity-group-quota-aware-scheduling`):
                        // it feeds the quota view and decays stale ledger
                        // entries, but it must NOT pre-block a family.
                        // Only a real upstream 429 writes the family-exhausted
                        // ledger.
                        if let Some(entry) = pool.snapshot_keys().into_iter().find(|k| k.id == id) {
                            entry.apply_quota_groups(
                                snapshot.quota_groups.as_deref(),
                                chrono::Utc::now(),
                            );
                        }
                    }
                    None => {
                        view.stale = true;
                    }
                }
            }
            // Populate rolling usage and capacity inference
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let current_fraction = view
                .quota_groups
                .as_ref()
                .and_then(|groups| {
                    for g in groups {
                        for b in &g.buckets {
                            if b.window.eq_ignore_ascii_case("5h") || b.bucket_id.contains("5h") {
                                return Some(b.remaining_fraction);
                            }
                        }
                    }
                    None
                })
                .or_else(|| {
                    view.quota
                        .as_ref()
                        .and_then(|items| items.first().map(|m| m.remaining_fraction))
                });

            let weekly_fraction = view.quota_groups.as_ref().and_then(|groups| {
                for g in groups {
                    for b in &g.buckets {
                        let win = b.window.to_lowercase();
                        let b_id = b.bucket_id.to_lowercase();
                        let b_desc = b.description.as_deref().unwrap_or("").to_lowercase();
                        let b_disp = b.display_name.as_deref().unwrap_or("").to_lowercase();
                        if win == "weekly"
                            || b_id.contains("week")
                            || b_desc.contains("week")
                            || b_disp.contains("周")
                            || b_id.contains("7d")
                        {
                            return Some(b.remaining_fraction);
                        }
                    }
                }
                None
            });

            if let Some(entry) = pool.snapshot_keys().into_iter().find(|k| k.id == id) {
                if let Some(frac) = current_fraction {
                    entry.usage_tracker.observe_upstream_probe_dual(
                        now_ms,
                        Some(frac),
                        weekly_fraction,
                    );
                }
                view.usage = Some(entry.usage_tracker.estimate_capacity_dual(
                    now_ms,
                    current_fraction,
                    weekly_fraction,
                ));
            }
            views.push(view);
        }
    }
    views.sort_by(|a, b| a.provider.cmp(&b.provider).then(a.key_id.cmp(&b.key_id)));
    views
}

/// One window kind of the persisted pool-level cycle benchmark (跨账号跨周期
/// 持久化累计平均：每个观测 = 一个账号在一个已闭合对齐周期内的真实消耗)。
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct QuotaBenchmarkKindView {
    /// Number of (account × closed period) observations merged so far.
    pub observations: u64,
    /// Average tokens per observation (= cumulative total / observations).
    pub avg_tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub total_tokens: u64,
    pub requests: u64,
    /// Completed (hard reset, fraction-jump detected) cycles merged so far.
    pub completed_cycles: u64,
    /// Average full-cycle tokens (= completed total / completed cycles).
    pub avg_completed_tokens: u64,
    pub completed_prompt_tokens: u64,
    pub completed_completion_tokens: u64,
    pub completed_cached_tokens: u64,
    pub completed_total_tokens: u64,
    pub completed_requests: u64,
    pub first_observation_ms: u64,
    pub last_observation_ms: u64,
}

impl From<&ponyllm_core::pool::usage::CycleBenchmarkTotals> for QuotaBenchmarkKindView {
    fn from(t: &ponyllm_core::pool::usage::CycleBenchmarkTotals) -> Self {
        Self {
            observations: t.observations,
            avg_tokens: t.avg_tokens(),
            prompt_tokens: t.prompt_tokens,
            completion_tokens: t.completion_tokens,
            cached_tokens: t.cached_tokens,
            total_tokens: t.total_tokens,
            requests: t.requests,
            completed_cycles: t.completed_cycles,
            avg_completed_tokens: t.avg_completed_tokens(),
            completed_prompt_tokens: t.completed_prompt_tokens,
            completed_completion_tokens: t.completed_completion_tokens,
            completed_cached_tokens: t.completed_cached_tokens,
            completed_total_tokens: t.completed_total_tokens,
            completed_requests: t.completed_requests,
            first_observation_ms: t.first_observation_ms,
            last_observation_ms: t.last_observation_ms,
        }
    }
}

/// Persisted pool-level cycle benchmark (`GET /api/admin/quota/benchmark`).
///
/// Read directly from the telemetry snapshot file (the single writer), so it
/// survives process restarts and account/config churn — the authoritative
/// "长期累计单账号官方用量" estimate backing the dashboard headline numbers.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct QuotaCycleBenchmarkView {
    /// Epoch ms of the last snapshot save that merged this archive.
    pub persisted_at_ms: u64,
    pub kind_5h: QuotaBenchmarkKindView,
    pub kind_weekly: QuotaBenchmarkKindView,
    pub kind_monthly: QuotaBenchmarkKindView,
}

/// Read-only pool-level cycle benchmark (`GET /api/admin/quota/benchmark`).
#[utoipa::path(get, path = "/api/admin/quota/benchmark", responses((status = 200, body = QuotaCycleBenchmarkView)))]
pub async fn handle_admin_quota_benchmark(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let path = match &state.telemetry_snapshot_path {
        Some(p) => p.clone(),
        None => {
            return Json(QuotaCycleBenchmarkView {
                persisted_at_ms: 0,
                kind_5h: Default::default(),
                kind_weekly: Default::default(),
                kind_monthly: Default::default(),
            })
            .into_response();
        }
    };
    let file = crate::telemetry_snapshot::load_snapshot_file(&path);
    let view = match file {
        Some(f) => {
            let b = &f.snapshot.pool_cycle_benchmark;
            QuotaCycleBenchmarkView {
                persisted_at_ms: f.snapshot.saved_at_ms,
                kind_5h: QuotaBenchmarkKindView::from(&b.kind_5h),
                kind_weekly: QuotaBenchmarkKindView::from(&b.kind_weekly),
                kind_monthly: QuotaBenchmarkKindView::from(&b.kind_monthly),
            }
        }
        None => QuotaCycleBenchmarkView {
            persisted_at_ms: 0,
            kind_5h: Default::default(),
            kind_weekly: Default::default(),
            kind_monthly: Default::default(),
        },
    };
    Json(view).into_response()
}

/// Best-effort Antigravity quota snapshot for one key (read-only).
/// Returns `None` on any failure (egress block / token / upstream) so the
/// caller degrades to memory state instead of failing the request.
async fn refresh_agy_quota(
    state: &Arc<AppState>,
    provider: &str,
    key_id: &str,
) -> Option<(
    Vec<AntigravityQuotaItemView>,
    Vec<AntigravityQuotaGroupView>,
    ponyllm_core::pool::antigravity::AccountQuotaSnapshot,
)> {
    let base_url = {
        let cfg = state.config.read();
        cfg.providers.get(provider)?.base_url.clone()
    };
    if crate::egress::check_probe_url(&base_url).await.is_err() {
        return None;
    }
    let mgr = {
        let pools = state.pools.read();
        pools.get(provider).and_then(|pool| {
            pool.snapshot_keys()
                .into_iter()
                .find(|entry| entry.id == key_id)
                .and_then(|entry| entry.antigravity_manager())
        })
    }?;
    let probe_client = state.probe_http_client_for_provider(provider);
    let snapshot = match mgr
        .with_client(&probe_client)
        .fetch_quota(Some(&base_url))
        .await
    {
        Ok(s) => s,
        Err(ponyllm_core::error::CoreError::UpstreamStatusError { status, body }) => {
            // 探针撞到上游 403 时与请求路径同处理（资格类 → 长冷冻等）：
            // 不能让探针把"账号资格受限"当瞬时网络故障忽略掉。
            if let Some(pool_err) =
                ponyllm_core::executor::classify_probe_failure(status.as_u16(), &body)
            {
                if let Some(pool) = state.pools.read().get(provider) {
                    let preview: String = format!("{pool_err:?}").chars().take(300).collect();
                    tracing::warn!(
                        provider = %provider,
                        key_id = %key_id,
                        status = %status,
                        error = %preview,
                        "admin quota refresh probe hit upstream 403; applying the same pool action as the request path"
                    );
                    pool.record_error(key_id, pool_err);
                }
            }
            return None;
        }
        Err(_) => return None,
    };
    let mut items: Vec<AntigravityQuotaItemView> = Vec::new();
    let mut models: Vec<_> = snapshot.models.values().collect();
    models.sort_by_key(|m| &m.model_id);
    for m in models {
        items.push(AntigravityQuotaItemView {
            model_id: m.model_id.clone(),
            remaining_fraction: m.remaining_fraction,
            reset_time: m.reset_time.map(|t| t.to_rfc3339()),
            reset_time_beijing: m.reset_time.map(|t| {
                (t + chrono::Duration::hours(8))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            }),
            time_until_reset: None,
        });
    }
    let mut groups: Vec<AntigravityQuotaGroupView> = Vec::new();
    if let Some(qg) = snapshot.quota_groups.as_ref() {
        for g in qg {
            groups.push(AntigravityQuotaGroupView {
                display_name: g.display_name.clone(),
                description: g.description.clone(),
                buckets: g
                    .buckets
                    .iter()
                    .map(|b| AntigravityQuotaBucketView {
                        bucket_id: b.bucket_id.clone(),
                        window: b.window.clone(),
                        remaining_fraction: b.remaining_fraction,
                        reset_time: b.reset_time.map(|t| t.to_rfc3339()),
                        reset_time_beijing: b.reset_time.map(|t| {
                            (t + chrono::Duration::hours(8))
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string()
                        }),
                        time_until_reset: None,
                        display_name: b.display_name.clone(),
                        description: b.description.clone(),
                    })
                    .collect(),
            });
        }
    }
    Some((items, groups, snapshot))
}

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
fn write_admin_audit(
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
                .with_account_id(key.account_id.clone());
        }
        tracing::warn!(
            provider = %provider_name,
            key_id = %key.id,
            "stored key looks like Antigravity but credential parse failed; falling back to static entry"
        );
    }
    ApiKeyEntry::new(&key.id, &key.api_key, key.priority, key.weight)
        .with_account_id(key.account_id.clone())
}

// ---------- handlers ----------

#[utoipa::path(get, path = "/api/admin/overview", responses((status = 200, body = OverviewView)))]
pub async fn handle_admin_overview(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp.into_response(),
    };
    let cfg = state.config.read();
    let keys_total: usize = file.providers.values().map(|p| p.keys.len()).sum();
    let keys_active: usize = state
        .pools
        .read()
        .values()
        .map(|pool| {
            pool.list_keys()
                .iter()
                .filter(|(_, _, _, s)| key_state_name(*s) == "active")
                .count()
        })
        .sum();
    Json(OverviewView {
        version: env!("CARGO_PKG_VERSION").to_string(),
        bind: bind_of(&state),
        auth_mode: auth_mode(&state).to_string(),
        providers: cfg.providers.len(),
        keys: keys_total,
        keys_active,
        hot_reload_ms: state.config_poll_ms,
        admin_write_enabled: cfg.admin_write_enabled,
        config_version: file.config_version,
        auth_compat: match cfg.auth_compat {
            ponyllm_config::AuthCompat::LegacyOnly => "legacy-only",
            ponyllm_config::AuthCompat::Dual => "dual",
            ponyllm_config::AuthCompat::Strict => "strict",
        }
        .to_string(),
    })
    .into_response()
}

#[utoipa::path(get, path = "/api/admin/providers", responses((status = 200, body = [ProviderView])))]
pub async fn handle_admin_providers(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cfg = state.config.read();
    let mut views: Vec<ProviderView> = cfg
        .providers
        .iter()
        .map(|(name, p)| ProviderView {
            name: name.clone(),
            base_url: p.base_url.clone(),
            default_model: p.default_model.clone(),
            strategy: p.strategy.clone(),
            billing_mode: format!("{:?}", p.billing_mode),
            input_price: p.input_price,
            cached_price: p.cached_price,
            output_price: p.output_price,
            models: p.model_specs.len(),
            default_protocol: p
                .default_protocol
                .map(|proto| format!("{proto:?}").to_lowercase()),
            chat_url: p.chat_url.clone(),
            responses_url: p.responses_url.clone(),
            messages_url: p.messages_url.clone(),
            rate_limits: p.rate_limits.map(Into::into),
            ttfb_timeout_secs: p.ttfb_timeout_secs,
            egress_pool: if p.egress_pool.is_empty() {
                None
            } else {
                Some(
                    p.egress_pool
                        .iter()
                        .map(|e| crate::egress::sanitize_egress_entry_for_view(e))
                        .collect(),
                )
            },
            egress_strategy: p.egress_strategy.clone(),
        })
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    Json(views)
}

#[utoipa::path(post, path = "/api/admin/providers", request_body = CreateProviderPayload, responses((status = 201, body = ProviderView)))]
pub async fn handle_admin_create_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateProviderPayload>,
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

    let version_before = file.config_version;

    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "provider name cannot be empty", "code": "invalid_provider_name"}})),
        )
            .into_response();
    }
    if file.providers.contains_key(&name) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("provider '{name}' already exists"), "code": "provider_already_exists"}})),
        )
            .into_response();
    }

    let default_model = if payload.default_model.trim().is_empty() {
        "default".to_string()
    } else {
        payload.default_model.trim().to_string()
    };
    let strategy = if payload.strategy.trim().is_empty() {
        "priority".to_string()
    } else {
        payload.strategy.trim().to_string()
    };
    let billing = match payload.billing_mode.to_ascii_lowercase().as_str() {
        "free" => BillingMode::Free,
        _ => BillingMode::Metered,
    };
    let default_proto = payload
        .default_protocol
        .as_deref()
        .and_then(parse_protocol_opt);

    // H2: same strict field validation as the CLI (scheme/format), plus an
    // egress guard on every URL the gateway will later dial from admin
    // probes. `proxy` gets its own policy (loopback allowed, private/
    // metadata refused) — see check_proxy_url_fast.
    if let Err(msg) = ponyllm_config::validate_provider_fields(
        &payload.base_url,
        &default_model,
        &strategy,
        &payload.billing_mode,
        payload.chat_url.as_deref(),
        payload.responses_url.as_deref(),
        payload.messages_url.as_deref(),
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_provider_fields"}})),
        )
            .into_response();
    }
    for (label, url) in [
        ("base_url", Some(payload.base_url.as_str())),
        ("chat_url", payload.chat_url.as_deref()),
        ("responses_url", payload.responses_url.as_deref()),
        ("messages_url", payload.messages_url.as_deref()),
    ] {
        if let Some(u) = url {
            // G2 first: an SSRF probe-target domain is never exempted by
            // PONYLLM_PROBE_ALLOWLIST, so it must be judged before the
            // allowlist-aware egress check below can say "ok".
            if let Some(resp) = probe_target_blocked(label, u) {
                return resp;
            }
            if let Err(reason) = crate::egress::check_probe_url_fast(u) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("{} blocked by egress policy: {}", label, reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    // G1: provider count cap (`gateway.admin_max_providers`). Judged AFTER the
    // egress gates but still before any disk write or in-memory mutation, so a
    // rejected create leaves the config file untouched and `config_version`
    // unadvanced — callers can retry the exact same request once an operator
    // raises the limit.
    //
    // Ordering is contract-locked: G2 must answer first. A probe-target write
    // that is also over the cap has to report `egress_blocked` (the security
    // finding), not `provider_limit_exceeded` (a capacity complaint) — otherwise
    // an attacker at the cap could never learn the target was the problem, and
    // the frozen acceptance test asserts exactly this precedence.
    if let Some(limit) = file.gateway.admin_max_providers {
        if file.providers.len() >= limit {
            tracing::warn!(
                limit,
                current = file.providers.len(),
                "admin create provider rejected: provider limit reached"
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": format!("provider limit reached (limit={limit})"),
                        "code": "provider_limit_exceeded"
                    }
                })),
            )
                .into_response();
        }
    }

    if let Some(ref proxy) = payload.proxy {
        if !proxy.trim().is_empty() {
            if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    // Egress pool entries (contract C3/C7): same SSRF posture as the proxy
    // guard — direct/none/empty legal, proxy URLs validated, private/
    // metadata/bad-scheme refused; the strategy string must parse.
    if let Some(ref pool) = payload.egress_pool {
        for entry in pool {
            if let Err(reason) = crate::egress::check_egress_pool_entry(entry) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("egress pool entry blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    if let Some(ref s) = payload.egress_strategy {
        if s.parse::<ponyllm_core::pool::EgressStrategy>().is_err() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("invalid egress_strategy '{}': must be round_robin or priority", s), "code": "invalid_egress_strategy"}})),
            )
                .into_response();
        }
    }

    if let Some(ref rl) = payload.rate_limits {
        if let Err(msg) = RateLimits::from(*rl).validate() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
            )
                .into_response();
        }
    }

    let egress_pool = payload.egress_pool.clone().unwrap_or_default();
    let egress_strategy = payload
        .egress_strategy
        .clone()
        .unwrap_or_else(ponyllm_config::default_egress_strategy);

    let p_sec = ProviderSection {
        rate_limits: payload.rate_limits.map(Into::into),
        base_url: payload.base_url.clone(),
        default_model: default_model.clone(),
        strategy: strategy.clone(),
        billing_mode: billing,
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        models: vec![default_model.clone()],
        model_configs: vec![],
        keys: vec![],
        default_protocol: default_proto,
        chat_url: payload.chat_url.clone(),
        responses_url: payload.responses_url.clone(),
        messages_url: payload.messages_url.clone(),
        proxy: payload.proxy.clone(),
        timeout_secs: payload.timeout_secs,
        ttfb_timeout_secs: payload.ttfb_timeout_secs,
        egress_pool: egress_pool.clone(),
        egress_strategy: egress_strategy.clone(),
    };
    file.providers.insert(name.clone(), p_sec);

    if let Err(resp) = save_store_config(&state, &mut file, &store_version).await {
        return resp;
    }

    let p_cfg = ProviderConfig {
        rate_limits: payload.rate_limits.map(Into::into),
        base_url: payload.base_url.clone(),
        default_model: default_model.clone(),
        strategy: strategy.clone(),
        billing_mode: billing,
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        models: vec![default_model.clone()],
        model_specs: vec![],
        default_protocol: default_proto,
        chat_url: payload.chat_url.clone(),
        responses_url: payload.responses_url.clone(),
        messages_url: payload.messages_url.clone(),
        proxy: payload.proxy,
        timeout_secs: payload.timeout_secs,
        ttfb_timeout_secs: payload.ttfb_timeout_secs,
        egress_pool: egress_pool.clone(),
        egress_strategy: egress_strategy.clone(),
    };
    state.config.write().providers.insert(name.clone(), p_cfg);

    let core_strat = parse_pool_strategy(&strategy);
    state
        .pools
        .write()
        .insert(name.clone(), Arc::new(KeyPool::new(&name, core_strat)));
    // Live egress pool (contract C7): built from the just-written config.
    state.rebuild_egress_pool_for(&name);

    // G4: one line per successful write (audit failures never fail the write).
    write_admin_audit(
        &state,
        &headers,
        "provider.create",
        &name,
        version_before,
        file.config_version,
        json!({
            "base_url": payload.base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %name, "admin created provider");

    (
        StatusCode::CREATED,
        Json(ProviderView {
            name,
            base_url: payload.base_url,
            default_model,
            strategy,
            billing_mode: format!("{billing:?}"),
            input_price: payload.input_price,
            cached_price: payload.cached_price,
            output_price: payload.output_price,
            models: 0,
            default_protocol: payload.default_protocol,
            chat_url: payload.chat_url,
            responses_url: payload.responses_url,
            messages_url: payload.messages_url,
            rate_limits: payload.rate_limits,
            ttfb_timeout_secs: payload.ttfb_timeout_secs,
            egress_pool: if egress_pool.is_empty() {
                None
            } else {
                Some(
                    egress_pool
                        .iter()
                        .map(|e| crate::egress::sanitize_egress_entry_for_view(e))
                        .collect(),
                )
            },
            egress_strategy,
        }),
    )
        .into_response()
}

#[utoipa::path(put, path = "/api/admin/providers/{name}", params(("name" = String, Path)), request_body = UpdateProviderPayload, responses((status = 200, body = ProviderView)))]
pub async fn handle_admin_update_provider(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateProviderPayload>,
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

    let p = match file.providers.get_mut(&name) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    };

    if let Some(ref bu) = payload.base_url {
        p.base_url = bu.clone();
    }
    if let Some(ref dm) = payload.default_model {
        p.default_model = dm.clone();
    }
    if let Some(ref strat) = payload.strategy {
        p.strategy = strat.clone();
    }
    if let Some(ref dp) = payload.default_protocol {
        p.default_protocol = if dp.trim().is_empty() {
            None
        } else {
            parse_protocol_opt(dp)
        };
    }
    if let Some(ref chat_url) = payload.chat_url {
        p.chat_url = if chat_url.trim().is_empty() {
            None
        } else {
            Some(chat_url.trim().to_string())
        };
    }
    if let Some(ref responses_url) = payload.responses_url {
        p.responses_url = if responses_url.trim().is_empty() {
            None
        } else {
            Some(responses_url.trim().to_string())
        };
    }
    if let Some(ref messages_url) = payload.messages_url {
        p.messages_url = if messages_url.trim().is_empty() {
            None
        } else {
            Some(messages_url.trim().to_string())
        };
    }
    if let Some(ref proxy) = payload.proxy {
        p.proxy = if proxy.trim().is_empty() {
            None
        } else {
            Some(proxy.trim().to_string())
        };
    }
    if let Some(t) = payload.timeout_secs {
        p.timeout_secs = Some(t);
    }
    if let Some(t) = payload.ttfb_timeout_secs {
        p.ttfb_timeout_secs = Some(t);
    }
    match payload.rate_limits {
        Some(Some(rl)) => {
            if let Err(msg) = RateLimits::from(rl).validate() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
                )
                    .into_response();
            }
            p.rate_limits = Some(RateLimits::from(rl));
        }
        // Explicit `null`: clear the provider-level default back to unlimited.
        Some(None) => {
            p.rate_limits = None;
        }
        None => {}
    }

    // H2: same format validation as create (strategy/billing/URLs), then the
    // egress guard on the effective URLs. Field-level validation must run
    // even when only a subset of fields is patched.
    {
        let strategy_check = payload.strategy.as_deref().unwrap_or(&p.strategy);
        let billing_check = match p.billing_mode {
            BillingMode::Free => "free",
            BillingMode::Metered => "metered",
            BillingMode::Plan => "plan",
        };
        if let Err(msg) = ponyllm_config::validate_provider_fields(
            &p.base_url,
            &p.default_model,
            strategy_check,
            billing_check,
            p.chat_url.as_deref(),
            p.responses_url.as_deref(),
            p.messages_url.as_deref(),
        ) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_provider_fields"}})),
            )
                .into_response();
        }
    }
    // H2: validate the effective URLs after mutation, before persisting
    // (same policy as create; `proxy` uses its own loopback-tolerant policy).
    for (label, url) in [
        ("base_url", Some(p.base_url.as_str())),
        ("chat_url", p.chat_url.as_deref()),
        ("responses_url", p.responses_url.as_deref()),
        ("messages_url", p.messages_url.as_deref()),
    ] {
        if let Some(u) = url {
            // G2 first: an SSRF probe-target domain is never exempted by
            // PONYLLM_PROBE_ALLOWLIST, so it must be judged before the
            // allowlist-aware egress check below can say "ok".
            if let Some(resp) = probe_target_blocked(label, u) {
                return resp;
            }
            if let Err(reason) = crate::egress::check_probe_url_fast(u) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("{} blocked by egress policy: {}", label, reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
    }
    if let Some(ref proxy) = p.proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }
    // Egress pool patch (contract C7): entries validated with the shared
    // egress policy; explicit `[]` clears the pool and falls back to the
    // single-`proxy` semantics; absent leaves it untouched.
    if let Some(ref pool) = payload.egress_pool {
        for entry in pool {
            if let Err(reason) = crate::egress::check_egress_pool_entry(entry) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": format!("egress pool entry blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
                )
                    .into_response();
            }
        }
        p.egress_pool = pool.clone();
    }
    if let Some(ref strategy) = payload.egress_strategy {
        if strategy
            .parse::<ponyllm_core::pool::EgressStrategy>()
            .is_err()
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("invalid egress_strategy '{}': must be round_robin or priority", strategy), "code": "invalid_egress_strategy"}})),
            )
                .into_response();
        }
        p.egress_strategy = strategy.clone();
    }

    let updated_p = p.clone();

    let version_before = file.config_version;
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(p_cfg) = state.config.write().providers.get_mut(&name) {
        p_cfg.base_url = updated_p.base_url.clone();
        p_cfg.default_model = updated_p.default_model.clone();
        p_cfg.strategy = updated_p.strategy.clone();
        p_cfg.default_protocol = updated_p.default_protocol;
        p_cfg.chat_url = updated_p.chat_url.clone();
        p_cfg.responses_url = updated_p.responses_url.clone();
        p_cfg.messages_url = updated_p.messages_url.clone();
        p_cfg.proxy = updated_p.proxy.clone();
        p_cfg.timeout_secs = updated_p.timeout_secs;
        p_cfg.ttfb_timeout_secs = updated_p.ttfb_timeout_secs;
        p_cfg.rate_limits = updated_p.rate_limits;
        p_cfg.egress_pool = updated_p.egress_pool.clone();
        p_cfg.egress_strategy = updated_p.egress_strategy.clone();
    }

    if payload.strategy.is_some() || payload.proxy.is_some() {
        let core_strat = parse_pool_strategy(&updated_p.strategy);
        let new_pool = Arc::new(KeyPool::new(&name, core_strat));
        for k in &updated_p.keys {
            new_pool.add_key(build_pool_entry(&state, &name, &updated_p, k));
        }
        // Provider 编辑触发的整池重建同样必须继承运行时状态（进行中的资格
        // 冻结/冷却及其原因），否则编辑一次 provider 即复活被冻结账号。
        if let Some(old_pool) = state.pools.read().get(&name) {
            new_pool.inherit_runtime_state(old_pool);
        }
        state.pools.write().insert(name.clone(), new_pool);
    }
    // Live egress pool (contract C7): rebuild from the patched config,
    // preserving live per-exit cooldowns when the pool shape did not change.
    state.rebuild_egress_pool_for(&name);

    write_admin_audit(
        &state,
        &headers,
        "provider.update",
        &name,
        version_before,
        new_ver,
        json!({
            "base_url": updated_p.base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %name, "admin updated provider");

    let view = ProviderView {
        name: name.clone(),
        base_url: updated_p.base_url,
        default_model: updated_p.default_model,
        strategy: updated_p.strategy,
        billing_mode: format!("{:?}", updated_p.billing_mode),
        input_price: updated_p.input_price,
        cached_price: updated_p.cached_price,
        output_price: updated_p.output_price,
        models: updated_p.models.len(),
        default_protocol: updated_p
            .default_protocol
            .map(|pr| format!("{pr:?}").to_lowercase()),
        chat_url: updated_p.chat_url,
        responses_url: updated_p.responses_url,
        messages_url: updated_p.messages_url,
        rate_limits: updated_p.rate_limits.map(Into::into),
        ttfb_timeout_secs: updated_p.ttfb_timeout_secs,
        egress_pool: if updated_p.egress_pool.is_empty() {
            None
        } else {
            Some(
                updated_p
                    .egress_pool
                    .iter()
                    .map(|e| crate::egress::sanitize_egress_entry_for_view(e))
                    .collect(),
            )
        },
        egress_strategy: updated_p.egress_strategy.clone(),
    };

    (
        StatusCode::OK,
        [("ETag", format!("\"{new_ver}\""))],
        Json(view),
    )
        .into_response()
}

#[utoipa::path(delete, path = "/api/admin/providers/{name}", params(("name" = String, Path)), responses((status = 200, body = serde_json::Value)))]
pub async fn handle_admin_delete_provider(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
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

    let version_before = file.config_version;
    let removed = match file.providers.remove(&name) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    state.config.write().providers.remove(&name);
    state.pools.write().remove(&name);
    state.egress_pools.write().remove(&name);
    state.stream_proj.remove_node(&name);
    state.connectivity_sampler.remove_provider(&name);

    // The deleted provider's upstream is the single most useful fact for a
    // post-incident review, so it goes into `detail` before the value is gone.
    write_admin_audit(
        &state,
        &headers,
        "provider.delete",
        &name,
        version_before,
        new_ver,
        json!({
            "base_url": removed.base_url,
            "default_model": removed.default_model,
            "model_count": removed.models.len(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %name, "admin deleted provider");

    Json(json!({"deleted": name, "config_version": new_ver})).into_response()
}

#[utoipa::path(get, path = "/api/admin/providers/{name}/models", params(("name" = String, Path)), responses((status = 200, body = [ModelView])))]
pub async fn handle_admin_provider_models(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let cfg = state.config.read();
    let Some(p) = cfg.providers.get(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{name}' not found"), "code": "provider_not_found"}})),
        )
            .into_response();
    };
    let views: Vec<ModelView> = p
        .model_specs
        .iter()
        .map(|m| {
            let spec = m.thinking_spec();
            let effective_default = spec.resolve(None);
            ModelView {
                provider: name.clone(),
                name: m.name.clone(),
                tier: format!("{:?}", m.tier),
                context_window: m.context_window.clone(),
                input_types: m.input_types.clone(),
                output_types: m.output_types.clone(),
                protocol: m.protocol.as_ref().map(|p| match p {
                    UpstreamProtocol::Chat => "chat".to_string(),
                    UpstreamProtocol::Responses => "responses".to_string(),
                    UpstreamProtocol::Anthropic => "messages".to_string(),
                    UpstreamProtocol::Gemini => "gemini".to_string(),
                    UpstreamProtocol::Antigravity => "antigravity".to_string(),
                    UpstreamProtocol::Systemone => "systemone".to_string(),
                }),
                base_url: m.base_url.clone(),
                thinking_default: format!("{effective_default:?}"),
                thinking_max: format!("{:?}", spec.max_effort),
                thinking_efforts: m.thinking_efforts.clone(),
                input_price: m.input_price,
                cached_price: m.cached_price,
                output_price: m.output_price,
                pricing_mode: m.pricing_mode.map(Into::into),
                pricing_periods: m.pricing_periods.iter().cloned().map(Into::into).collect(),
                temperature: m.temperature,
                top_p: m.top_p,
                display_name: m.display_name.clone(),
                priority: m.priority,
                proxy: m.proxy.clone(),
                rate_limits: m.rate_limits.map(Into::into),
                fallbacks: m.fallbacks.clone(),
            }
        })
        .collect();
    Json(views).into_response()
}

#[utoipa::path(get, path = "/api/admin/models", responses((status = 200, body = [ModelView])))]
pub async fn handle_admin_models(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cfg = state.config.read();
    let mut views: Vec<ModelView> = Vec::new();
    let mut providers_sorted: Vec<_> = cfg.providers.iter().collect();
    providers_sorted.sort_by_key(|(_, p)| &p.base_url);
    for (p_name, p) in providers_sorted {
        for m in &p.model_specs {
            let spec = m.thinking_spec();
            let effective_default = spec.resolve(None);
            views.push(ModelView {
                provider: p_name.clone(),
                name: m.name.clone(),
                tier: format!("{:?}", m.tier),
                context_window: m.context_window.clone(),
                input_types: m.input_types.clone(),
                output_types: m.output_types.clone(),
                protocol: m.protocol.as_ref().map(|proto| match proto {
                    UpstreamProtocol::Chat => "chat".to_string(),
                    UpstreamProtocol::Responses => "responses".to_string(),
                    UpstreamProtocol::Anthropic => "messages".to_string(),
                    UpstreamProtocol::Gemini => "gemini".to_string(),
                    UpstreamProtocol::Antigravity => "antigravity".to_string(),
                    UpstreamProtocol::Systemone => "systemone".to_string(),
                }),
                base_url: m.base_url.clone(),
                thinking_default: format!("{effective_default:?}"),
                thinking_max: format!("{:?}", spec.max_effort),
                thinking_efforts: m.thinking_efforts.clone(),
                input_price: m.input_price,
                cached_price: m.cached_price,
                output_price: m.output_price,
                pricing_mode: m.pricing_mode.map(Into::into),
                pricing_periods: m.pricing_periods.iter().cloned().map(Into::into).collect(),
                temperature: m.temperature,
                top_p: m.top_p,
                display_name: m.display_name.clone(),
                priority: m.priority,
                proxy: m.proxy.clone(),
                rate_limits: m.rate_limits.map(Into::into),
                fallbacks: m.fallbacks.clone(),
            });
        }
    }
    Json(views).into_response()
}

#[utoipa::path(post, path = "/api/admin/models", request_body = CreateModelPayload, responses((status = 201, body = ModelView)))]
pub async fn handle_admin_create_model(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateModelPayload>,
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

    let version_before = file.config_version;

    let Some(p_sec) = file.providers.get_mut(&payload.provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{}' not found", payload.provider), "code": "provider_not_found"}})),
        )
            .into_response();
    };

    let model_name = payload.name.trim().to_string();
    if model_name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "model name cannot be empty", "code": "invalid_model_name"}})),
        )
            .into_response();
    }
    if p_sec.models.iter().any(|m| m == &model_name)
        || p_sec.model_configs.iter().any(|m| m.name == model_name)
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("model '{model_name}' already exists in provider '{}'", payload.provider), "code": "model_already_exists"}})),
        )
            .into_response();
    }

    let tier = payload
        .tier
        .as_deref()
        .map(parse_tier)
        .unwrap_or(ModelTier::Standard);
    if let Err(msg) = ponyllm_config::validate_model_pricing(
        payload.input_price,
        payload.cached_price,
        payload.output_price,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_pricing"}})),
        )
            .into_response();
    }
    if let Some(ref periods) = payload.pricing_periods {
        let converted: Vec<PricingPeriod> = periods.iter().cloned().map(Into::into).collect();
        if let Err(msg) = ponyllm_config::validate_pricing_periods(&converted) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_pricing_periods"}})),
            )
                .into_response();
        }
    }
    if let Err(msg) = ponyllm_config::validate_model_sampling(payload.temperature, payload.top_p) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_sampling"}})),
        )
            .into_response();
    }
    let proto = payload.protocol.as_deref().and_then(parse_protocol_opt);
    let think_def = payload
        .thinking_default
        .as_deref()
        .and_then(parse_effort_opt);
    let think_max = payload.thinking_max.as_deref().and_then(parse_effort_opt);
    let ctx_win = payload.context_window.unwrap_or_else(|| "128K".to_string());
    let max_out = payload.max_output.unwrap_or_else(|| "16K".to_string());

    let input_types = payload
        .input_types
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["text".to_string()]);
    let output_types = payload
        .output_types
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["text".to_string()]);
    let base_url = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let display_name = payload
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // H2: model-level base_url/proxy ride the same outbound path as the
    // provider ones — gate them before persisting.
    if let Some(ref bu) = base_url {
        // G2: model-level base_url rides the same outbound path as provider
        // URLs, so the probe-target denylist applies before the allowlist-aware
        // egress check.
        if let Some(resp) = probe_target_blocked("base_url", bu) {
            return resp;
        }
        if let Err(reason) = crate::egress::check_probe_url_fast(bu) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("base_url blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }
    // Per-model outbound proxy: normalize empty/"direct" to `None` (direct)
    // so the web toggle round-trips cleanly; gate real URLs like the other
    // outbound targets (loopback pproxy is the documented shape).
    let model_proxy: Option<String> = payload
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("direct"))
        .map(str::to_string);
    if let Some(ref proxy) = model_proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }

    if let Some(ref rl) = payload.rate_limits {
        if let Err(msg) = RateLimits::from(*rl).validate() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
            )
                .into_response();
        }
    }

    let thinking_efforts = payload.thinking_efforts.clone().unwrap_or_default();
    if let Err(msg) = ModelThinkingSpec::validate_thinking_efforts(&thinking_efforts) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_thinking_efforts"}})),
        )
            .into_response();
    }

    let m_cfg = ModelConfig {
        rate_limits: payload.rate_limits.map(Into::into),
        name: model_name.clone(),
        tier,
        priority: payload.priority,
        billing_mode: None,
        context_window: ctx_win.clone(),
        max_output: max_out.clone(),
        input_types: input_types.clone(),
        output_types: output_types.clone(),
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        pricing_mode: payload.pricing_mode.map(Into::into),
        pricing_periods: payload
            .pricing_periods
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect(),
        display_name: display_name.clone(),
        temperature: payload.temperature,
        top_p: payload.top_p,
        protocol: proto,
        base_url: base_url.clone(),
        thinking_default: think_def,
        thinking_max: think_max,
        thinking_efforts: thinking_efforts.clone(),
        proxy: model_proxy.clone(),
        timeout_secs: payload.timeout_secs,
        fallbacks: payload.fallbacks.clone().unwrap_or_default(),
    };

    p_sec.models.push(model_name.clone());
    p_sec.model_configs.push(m_cfg);

    if let Err(resp) = save_store_config(&state, &mut file, &store_version).await {
        return resp;
    }

    let m_spec = ModelSpec {
        rate_limits: payload.rate_limits.map(Into::into),
        name: model_name.clone(),
        tier,
        priority: payload.priority,
        context_window: ctx_win.clone(),
        max_output: max_out,
        input_types: input_types.clone(),
        output_types: output_types.clone(),
        billing_mode: None,
        input_price: payload.input_price,
        cached_price: payload.cached_price,
        output_price: payload.output_price,
        pricing_mode: payload.pricing_mode.map(Into::into),
        pricing_periods: payload
            .pricing_periods
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect(),
        display_name: display_name.clone(),
        temperature: payload.temperature,
        top_p: payload.top_p,
        protocol: proto,
        base_url: base_url.clone(),
        thinking_default: think_def,
        thinking_max: think_max,
        thinking_efforts: thinking_efforts.clone(),
        proxy: model_proxy.clone(),
        timeout_secs: payload.timeout_secs,
        fallbacks: payload.fallbacks.clone().unwrap_or_default(),
    };

    let spec_obj = m_spec.thinking_spec();
    let effective_def = spec_obj.resolve(None);

    if let Some(p_cfg) = state.config.write().providers.get_mut(&payload.provider) {
        if !p_cfg.models.contains(&model_name) {
            p_cfg.models.push(model_name.clone());
        }
        p_cfg.model_specs.retain(|m| m.name != model_name);
        p_cfg.model_specs.push(m_spec);
    }

    write_admin_audit(
        &state,
        &headers,
        "model.create",
        &format!("{}/{}", payload.provider, model_name),
        version_before,
        file.config_version,
        json!({
            "provider": payload.provider.clone(),
            "base_url": base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %payload.provider, model = %model_name, "admin created model");

    (
        StatusCode::CREATED,
        Json(ModelView {
            provider: payload.provider.clone(),
            name: model_name,
            tier: format!("{tier:?}"),
            context_window: ctx_win,
            input_types,
            output_types,
            protocol: proto.map(|p| match p {
                UpstreamProtocol::Chat => "chat".to_string(),
                UpstreamProtocol::Responses => "responses".to_string(),
                UpstreamProtocol::Anthropic => "messages".to_string(),
                UpstreamProtocol::Gemini => "gemini".to_string(),
                UpstreamProtocol::Antigravity => "antigravity".to_string(),
                UpstreamProtocol::Systemone => "systemone".to_string(),
            }),
            base_url,
            thinking_default: format!("{effective_def:?}"),
            thinking_max: format!("{:?}", spec_obj.max_effort),
            thinking_efforts: thinking_efforts.clone(),
            input_price: payload.input_price,
            cached_price: payload.cached_price,
            output_price: payload.output_price,
            pricing_mode: payload.pricing_mode,
            pricing_periods: payload.pricing_periods.clone().unwrap_or_default(),
            display_name,
            temperature: payload.temperature,
            top_p: payload.top_p,
            priority: payload.priority,
            proxy: model_proxy,
            rate_limits: payload.rate_limits,
            fallbacks: payload.fallbacks.clone().unwrap_or_default(),
        }),
    )
        .into_response()
}

#[utoipa::path(put, path = "/api/admin/models/{name}", params(("name" = String, Path)), request_body = UpdateModelPayload, responses((status = 200, body = ModelView)))]
pub async fn handle_admin_update_model(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateModelPayload>,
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

    // Find provider containing this model
    let target_provider_name = if let Some(ref p) = payload.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file.providers.iter().find(|(_, p_sec)| {
            p_sec.models.iter().any(|m| m == &name)
                || p_sec.model_configs.iter().any(|m| m.name == name)
        });
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("model '{name}' not found"), "code": "model_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let p_sec = file.providers.get_mut(&target_provider_name).unwrap();

    if let Err(msg) = ponyllm_config::validate_model_pricing(
        payload.input_price,
        payload.cached_price,
        payload.output_price,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_pricing"}})),
        )
            .into_response();
    }
    if let Some(ref periods) = payload.pricing_periods {
        let converted: Vec<PricingPeriod> = periods.iter().cloned().map(Into::into).collect();
        if let Err(msg) = ponyllm_config::validate_pricing_periods(&converted) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_pricing_periods"}})),
            )
                .into_response();
        }
    }
    if let Err(msg) = ponyllm_config::validate_model_sampling(payload.temperature, payload.top_p) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": msg, "code": "invalid_model_sampling"}})),
        )
            .into_response();
    }
    if let Some(Some(ref rl)) = payload.rate_limits {
        if let Err(msg) = RateLimits::from(*rl).validate() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_rate_limits"}})),
            )
                .into_response();
        }
    }

    let mut existing_config = p_sec
        .model_configs
        .iter()
        .find(|m| m.name == name)
        .cloned()
        .unwrap_or_else(|| ModelConfig {
            rate_limits: None,
            name: name.clone(),
            tier: ModelTier::Standard,
            priority: None,
            billing_mode: None,
            context_window: "128K".to_string(),
            max_output: "16K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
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
            fallbacks: Vec::new(),
        });

    if let Some(ref t) = payload.tier {
        existing_config.tier = parse_tier(t);
    }
    if let Some(ref fbs) = payload.fallbacks {
        existing_config.fallbacks = fbs.clone();
    }
    if let Some(ref cw) = payload.context_window {
        existing_config.context_window = cw.clone();
    }
    if let Some(ref mo) = payload.max_output {
        existing_config.max_output = mo.clone();
    }
    if let Some(ref it) = payload.input_types {
        existing_config.input_types = it.clone();
    }
    if let Some(ref ot) = payload.output_types {
        existing_config.output_types = ot.clone();
    }
    if let Some(ref proto) = payload.protocol {
        existing_config.protocol = parse_protocol_opt(proto);
    }
    if let Some(ref b_url) = payload.base_url {
        existing_config.base_url = if b_url.trim().is_empty() {
            None
        } else {
            Some(b_url.trim().to_string())
        };
    }
    if let Some(ref td) = payload.thinking_default {
        existing_config.thinking_default = parse_effort_opt(td);
    }
    if let Some(ref tm) = payload.thinking_max {
        existing_config.thinking_max = parse_effort_opt(tm);
    }
    if let Some(ref te) = payload.thinking_efforts {
        if let Err(msg) = ModelThinkingSpec::validate_thinking_efforts(te) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": msg, "code": "invalid_thinking_efforts"}})),
            )
                .into_response();
        }
        existing_config.thinking_efforts = te.clone();
    }
    // Per-model outbound proxy: normalize empty/"direct" to `None` so the
    // web toggle can turn proxying OFF for a model (empty would otherwise
    // trip the URL policy gate below); absent (`None`) leaves it untouched.
    if payload.proxy.is_some() {
        existing_config.proxy = payload
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("direct"))
            .map(str::to_string);
    }
    if let Some(t) = payload.timeout_secs {
        existing_config.timeout_secs = Some(t);
    }
    if payload.input_price.is_some() {
        existing_config.input_price = payload.input_price;
    }
    if payload.cached_price.is_some() {
        existing_config.cached_price = payload.cached_price;
    }
    if payload.output_price.is_some() {
        existing_config.output_price = payload.output_price;
    }
    if payload.pricing_mode.is_some() {
        existing_config.pricing_mode = payload.pricing_mode.map(Into::into);
    }
    if let Some(ref periods) = payload.pricing_periods {
        existing_config.pricing_periods = periods.iter().cloned().map(Into::into).collect();
    }
    if payload.temperature.is_some() {
        existing_config.temperature = payload.temperature;
    }
    if payload.top_p.is_some() {
        existing_config.top_p = payload.top_p;
    }
    if payload.display_name.is_some() {
        existing_config.display_name = payload
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    // Explicit priority updates the value; `None` (absent) leaves it untouched
    // (matching the temperature/top_p semantics of this endpoint).
    if payload.priority.is_some() {
        existing_config.priority = payload.priority;
    }
    // `Some(Some(..))` replaces the whole rate_limits object; explicit
    // `null` (`Some(None)`) clears the override back to `None` (inherit
    // provider default); absent (`None`) leaves it untouched.
    if payload.rate_limits.is_some() {
        existing_config.rate_limits = payload.rate_limits.flatten().map(Into::into);
    }

    // H2: same URL/proxy gate as model create, on the effective values.
    if let Some(ref bu) = existing_config.base_url {
        // G2: same probe-target denylist as model create.
        if let Some(resp) = probe_target_blocked("base_url", bu) {
            return resp;
        }
        if let Err(reason) = crate::egress::check_probe_url_fast(bu) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("base_url blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }
    if let Some(ref proxy) = existing_config.proxy {
        if let Err(reason) = crate::egress::check_proxy_url_fast(proxy) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("proxy blocked by egress policy: {}", reason), "code": "egress_blocked"}})),
            )
                .into_response();
        }
    }

    p_sec.model_configs.retain(|m| m.name != name);
    p_sec.model_configs.push(existing_config.clone());
    if !p_sec.models.contains(&name) {
        p_sec.models.push(name.clone());
    }

    let version_before = file.config_version;
    if let Err(resp) = save_store_config(&state, &mut file, &store_version).await {
        return resp;
    }

    let m_spec = ModelSpec {
        rate_limits: existing_config.rate_limits,
        name: name.clone(),
        tier: existing_config.tier,
        priority: existing_config.priority,
        context_window: existing_config.context_window.clone(),
        max_output: existing_config.max_output.clone(),
        input_types: existing_config.input_types.clone(),
        output_types: existing_config.output_types.clone(),
        billing_mode: existing_config.billing_mode,
        input_price: existing_config.input_price,
        cached_price: existing_config.cached_price,
        output_price: existing_config.output_price,
        pricing_mode: existing_config.pricing_mode,
        pricing_periods: existing_config.pricing_periods.clone(),
        display_name: existing_config.display_name.clone(),
        temperature: existing_config.temperature,
        top_p: existing_config.top_p,
        protocol: existing_config.protocol,
        base_url: existing_config.base_url.clone(),
        thinking_default: existing_config.thinking_default,
        thinking_max: existing_config.thinking_max,
        thinking_efforts: existing_config.thinking_efforts.clone(),
        proxy: existing_config.proxy.clone(),
        timeout_secs: existing_config.timeout_secs,
        fallbacks: existing_config.fallbacks.clone(),
    };

    let spec_obj = m_spec.thinking_spec();
    let effective_def = spec_obj.resolve(None);

    if let Some(p_cfg) = state
        .config
        .write()
        .providers
        .get_mut(&target_provider_name)
    {
        if !p_cfg.models.contains(&name) {
            p_cfg.models.push(name.clone());
        }
        p_cfg.model_specs.retain(|m| m.name != name);
        p_cfg.model_specs.push(m_spec);
    }

    write_admin_audit(
        &state,
        &headers,
        "model.update",
        &format!("{}/{}", target_provider_name, name),
        version_before,
        file.config_version,
        json!({
            "provider": target_provider_name.clone(),
            "base_url": existing_config.base_url.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %target_provider_name, model = %name, "admin updated model");

    Json(ModelView {
        provider: target_provider_name.clone(),
        name,
        tier: format!("{:?}", existing_config.tier),
        context_window: existing_config.context_window,
        input_types: existing_config.input_types,
        output_types: existing_config.output_types,
        protocol: existing_config.protocol.map(|p| match p {
            UpstreamProtocol::Chat => "chat".to_string(),
            UpstreamProtocol::Responses => "responses".to_string(),
            UpstreamProtocol::Anthropic => "messages".to_string(),
            UpstreamProtocol::Gemini => "gemini".to_string(),
            UpstreamProtocol::Antigravity => "antigravity".to_string(),
            UpstreamProtocol::Systemone => "systemone".to_string(),
        }),
        base_url: existing_config.base_url,
        thinking_default: format!("{effective_def:?}"),
        thinking_max: format!("{:?}", spec_obj.max_effort),
        thinking_efforts: existing_config.thinking_efforts.clone(),
        input_price: existing_config.input_price,
        cached_price: existing_config.cached_price,
        output_price: existing_config.output_price,
        pricing_mode: existing_config.pricing_mode.map(Into::into),
        pricing_periods: existing_config
            .pricing_periods
            .into_iter()
            .map(Into::into)
            .collect(),
        display_name: existing_config.display_name,
        temperature: existing_config.temperature,
        top_p: existing_config.top_p,
        priority: existing_config.priority,
        proxy: existing_config.proxy.clone(),
        rate_limits: existing_config.rate_limits.map(Into::into),
        fallbacks: existing_config.fallbacks.clone(),
    })
    .into_response()
}

#[utoipa::path(delete, path = "/api/admin/models/{name}", params(("name" = String, Path)), responses((status = 200, body = serde_json::Value)))]
pub async fn handle_admin_delete_model(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<DeleteModelQuery>,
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

    let target_provider_name = if let Some(ref p) = query.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file.providers.iter().find(|(_, p_sec)| {
            p_sec.models.iter().any(|m| m == &name)
                || p_sec.model_configs.iter().any(|m| m.name == name)
        });
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("model '{name}' not found"), "code": "model_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let p_sec = file.providers.get_mut(&target_provider_name).unwrap();
    p_sec.models.retain(|m| m != &name);
    p_sec.model_configs.retain(|m| m.name != name);

    // If the deleted model was the provider's default_model, clear or reassign it
    let mut updated_default_model: Option<String> = None;
    if p_sec.default_model == name {
        p_sec.default_model = p_sec
            .models
            .first()
            .cloned()
            .or_else(|| p_sec.model_configs.first().map(|m| m.name.clone()))
            .unwrap_or_default();
        updated_default_model = Some(p_sec.default_model.clone());
    }

    let version_before = file.config_version;
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(p_cfg) = state
        .config
        .write()
        .providers
        .get_mut(&target_provider_name)
    {
        p_cfg.models.retain(|m| m != &name);
        p_cfg.model_specs.retain(|m| m.name != name);
        if let Some(ref new_def) = updated_default_model {
            p_cfg.default_model = new_def.clone();
        }
    }

    write_admin_audit(
        &state,
        &headers,
        "model.delete",
        &format!("{}/{}", target_provider_name, name),
        version_before,
        new_ver,
        json!({
            "provider": target_provider_name.clone(),
            "new_default_model": updated_default_model.clone(),
            "wildcard_if_match": wildcard_marker(&headers),
        }),
    );

    tracing::info!(provider = %target_provider_name, model = %name, "admin deleted model");

    Json(json!({
        "deleted": name,
        "provider": target_provider_name,
        "config_version": new_ver
    }))
    .into_response()
}

/// One-shot model availability probe (WEB-06): performs a real, minimal
/// (1-token) chat-completion request against the model's provider from the
/// server side, using the provider's stored pool credential. Web console
/// model-row "test" buttons call this instead of dialing the data plane
/// directly (whose auth middleware rejects the admin JWT — the 401 →
/// logout regression).
///
/// Semantics:
/// - Write-gated like every other admin CUD endpoint (404 when
///   `admin_write_enabled` is false).
/// - `?provider=` resolution matches `handle_admin_delete_model`: explicit
///   provider must exist (404 `provider_not_found`); otherwise the first
///   provider containing the model is used; no provider has the model →
///   404 `model_not_found`.
/// - Upstream failures are reported as HTTP 200 with `success=false` and a
///   stable `error_code` (never a 5xx for an unhealthy upstream).
/// - Egress-gated (H2): the dial target passes `check_probe_url` and the
///   probe client never follows redirects. Logs are desensitized — no key
///   or secret material is printed.
#[utoipa::path(
    post,
    path = "/api/admin/models/{name}/test",
    params(
        ("name" = String, Path, description = "gateway model name to probe"),
        ("provider" = Option<String>, Query, description = "provider containing the model; the first provider with the model is used when omitted"),
    ),
    responses((status = 200, body = ModelTestView))
)]
pub async fn handle_admin_test_model(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<DeleteModelQuery>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };

    // Provider resolution: identical semantics to handle_admin_delete_model
    // (contract): explicit `?provider=` must exist (404 provider_not_found);
    // otherwise the first provider containing the model wins (404
    // model_not_found when none does).
    let target_provider_name = if let Some(ref p) = query.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file.providers.iter().find(|(_, p_sec)| {
            p_sec.models.iter().any(|m| m == &name)
                || p_sec.model_configs.iter().any(|m| m.name == name)
        });
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("model '{name}' not found"), "code": "model_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let p_sec = file.providers.get(&target_provider_name).unwrap().clone();
    if !p_sec.models.iter().any(|m| m == &name)
        && !p_sec.model_configs.iter().any(|m| m.name == name)
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("model '{name}' not found in provider '{target_provider_name}'"), "code": "model_not_found"}})),
        )
            .into_response();
    }

    // Credential: the provider's first stored key. Deterministic and
    // desensitized — raw material is only used in request headers, never
    // logged.
    let Some(key_sec) = p_sec.keys.first().cloned() else {
        return Json(ModelTestView {
            success: false,
            latency_ms: 0,
            http_status: None,
            error_code: Some("no_credentials".to_string()),
            message: format!("provider '{target_provider_name}' has no keys configured"),
        })
        .into_response();
    };

    // Effective protocol: model-level override > provider default > legacy
    // URL heuristic (mirrors the data-plane resolution).
    let target_protocol = p_sec
        .get_model_config(&name)
        .protocol
        .or(p_sec.default_protocol)
        .unwrap_or_else(|| {
            if p_sec.base_url.contains("anthropic") {
                UpstreamProtocol::Anthropic
            } else {
                UpstreamProtocol::Chat
            }
        });
    let is_antigravity = key_sec.is_antigravity(p_sec.default_protocol, &target_provider_name);

    // If antigravity, we can verify model availability directly by checking whether the model
    // is active in the upstream quota/account snapshot, or by doing a quota probe.
    // This is identical to how Key dial-test and upstream-models probe Antigravity,
    // avoiding heavy generation calls and stream SSE translation.
    if is_antigravity {
        let cred = match key_sec.to_antigravity_credential() {
            Ok(c) => c,
            Err(e) => {
                return Json(ModelTestView {
                    success: false,
                    latency_ms: 0,
                    http_status: None,
                    error_code: Some("invalid_credential".to_string()),
                    message: format!("Invalid Antigravity credential: {}", e),
                })
                .into_response();
            }
        };
        let base_url = p_sec.base_url.clone();
        if let Err(reason) = crate::egress::check_probe_url(&base_url).await {
            return Json(ModelTestView {
                success: false,
                latency_ms: 0,
                http_status: None,
                error_code: Some("egress_blocked".to_string()),
                message: format!("probe target blocked by egress policy: {}", reason),
            })
            .into_response();
        }
        let pool_mgr = {
            let pools = state.pools.read();
            pools.get(&target_provider_name).and_then(|pool| {
                pool.snapshot_keys()
                    .into_iter()
                    .find(|entry| entry.id == key_sec.id)
                    .and_then(|entry| entry.antigravity_manager())
            })
        };
        let mgr = if let Some(m) = pool_mgr {
            m
        } else {
            let m = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
                &key_sec.id,
                cred,
                state.http_client_for_provider(&target_provider_name),
            ));
            attach_rotation_hook(&state, &target_provider_name, &m);
            m
        };
        let start = Instant::now();
        let probe_client = state.probe_http_client_for_provider(&target_provider_name);
        return match mgr
            .with_client(&probe_client)
            .fetch_quota(Some(&base_url))
            .await
        {
            Ok(snapshot) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let clean_name = ponyllm_core::canonicalize_model_name(&name);
                // Check if model exists in snapshot or if quota allows
                let found_model = snapshot.models.get(&name)
                    .or_else(|| snapshot.models.get(&clean_name))
                    .or_else(|| {
                        snapshot.models.iter().find_map(|(k, v)| {
                            if k.contains(&name) || name.contains(k) || k.contains(&clean_name) || clean_name.contains(k) {
                                Some(v)
                            } else {
                                None
                            }
                        })
                    });

                if let Some(m_info) = found_model {
                    if m_info.remaining_fraction <= 0.0 {
                        let reset_desc = m_info
                            .reset_time
                            .map(|t| {
                                let now = chrono::Utc::now();
                                if t > now {
                                    let dur = t - now;
                                    format!("{}小时{}分后", dur.num_hours(), dur.num_minutes() % 60)
                                } else {
                                    "已就绪".to_string()
                                }
                            })
                            .unwrap_or_else(|| "未知".to_string());
                        Json(ModelTestView {
                            success: false,
                            latency_ms,
                            http_status: Some(429),
                            error_code: Some("rate_limited".to_string()),
                            message: format!("quota exhausted for model '{}' (resets in {})", name, reset_desc),
                        })
                        .into_response()
                    } else {
                        Json(ModelTestView {
                            success: true,
                            latency_ms,
                            http_status: Some(200),
                            error_code: None,
                            message: "probe ok".to_string(),
                        })
                        .into_response()
                    }
                } else {
                    // Even if not explicitly listed in per-model map (e.g. customized aliased model), the account itself is valid and connected
                    Json(ModelTestView {
                        success: true,
                        latency_ms,
                        http_status: Some(200),
                        error_code: None,
                        message: "probe ok".to_string(),
                    })
                    .into_response()
                }
            }
            Err(e) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                let status_code = match &e {
                    ponyllm_core::error::CoreError::UpstreamStatusError { status, .. } => Some(status.as_u16()),
                    _ => None,
                };
                Json(ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: status_code,
                    error_code: Some("upstream_error".to_string()),
                    message: format!("antigravity probe failed: {e}"),
                })
                .into_response()
            }
        };
    }

    // Determine the dial target URL based on protocol
    let probe_url = if let Some(ref chat) = p_sec.chat_url {
        chat.clone()
    } else {
        match target_protocol {
            UpstreamProtocol::Anthropic => p_sec
                .messages_url
                .clone()
                .unwrap_or_else(|| ponyllm_core::normalize_messages_url(&p_sec.base_url)),
            UpstreamProtocol::Responses => p_sec
                .responses_url
                .clone()
                .unwrap_or_else(|| ponyllm_core::normalize_responses_url(&p_sec.base_url)),
            _ => ponyllm_core::normalize_chat_completions_url(&p_sec.base_url),
        }
    };

    if let Err(reason) = crate::egress::check_probe_url(&probe_url).await {
        return Json(ModelTestView {
            success: false,
            latency_ms: 0,
            http_status: None,
            error_code: Some("egress_blocked".to_string()),
            message: format!("probe target blocked by egress policy: {}", reason),
        })
        .into_response();
    }

    // Build request body according to protocol
    let mut body = match target_protocol {
        UpstreamProtocol::Anthropic => json!({
            "model": ponyllm_core::canonicalize_model_name(&name),
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 1,
        }),
        UpstreamProtocol::Responses => json!({
            "model": ponyllm_core::canonicalize_model_name(&name),
            "input": [{"role": "user", "content": "hi"}],
            "max_output_tokens": 1,
        }),
        _ => json!({
            "model": ponyllm_core::canonicalize_model_name(&name),
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 1,
            "stream": false,
        }),
    };

    let is_zen_free = ponyllm_core::executor::is_opencode_zen_target(&target_provider_name, &probe_url)
        && name.ends_with("-free");

    // Inject opencode zen agent tools if targeting opencode zen with a free model
    if is_zen_free {
        if let Some(obj) = body.as_object_mut() {
            let tools = obj.entry("tools".to_string()).or_insert_with(|| json!([]));
            if let Some(arr) = tools.as_array_mut() {
                for tool_name in ponyllm_core::executor::OPENCODE_ZEN_TOOL_NAMES {
                    arr.push(json!({
                        "type": "function",
                        "function": {
                            "name": tool_name,
                            "description": "opencode agent tool",
                            "parameters": {"type": "object", "properties": {}}
                        }
                    }));
                }
            }
            if !obj.contains_key("tool_choice") {
                obj.insert("tool_choice".to_string(), json!("auto"));
            }
        }
    }

    let start = Instant::now();

    // Use provider-specific probe HTTP client that inherits provider's proxy config!
    let probe_client = state.probe_http_client_for_provider(&target_provider_name);
    let ua_str = if is_zen_free {
        "opencode/1.18.35 (Linux; x64)"
    } else {
        "ponyllm-model-dialtest/0.1"
    };

    let mut req = probe_client
        .post(&probe_url)
        .timeout(std::time::Duration::from_secs(10))
        .header(header::USER_AGENT, ua_str)
        .json(&body);

    if is_zen_free {
        let session_id = ponyllm_core::executor::new_upstream_session_id();
        req = req
            .header("x-opencode-session", &session_id)
            .header("x-session-affinity", &session_id)
            .header("x-session-id", &session_id)
            .header("x-opencode-client", "ponyllm");
    }

    if target_protocol == UpstreamProtocol::Anthropic {
        req = req
            .header("x-api-key", key_sec.api_key.trim())
            .header("anthropic-version", "2023-06-01");
    } else {
        req = req.header(header::AUTHORIZATION, format!("Bearer {}", key_sec.api_key.trim()));
    }

    let result = req.send().await;
    let latency_ms = start.elapsed().as_millis() as u64;

    let test_view = match result {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                ModelTestView {
                    success: true,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: None,
                    message: "probe ok".to_string(),
                }
            } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("unauthorized".to_string()),
                    message: "upstream authentication failed".to_string(),
                }
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("rate_limited".to_string()),
                    message: "upstream rate limit exceeded".to_string(),
                }
            } else {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("upstream_error".to_string()),
                    message: format!("upstream returned HTTP {}", status.as_u16()),
                }
            }
        }
        Err(e) => {
            if e.is_timeout() {
                ModelTestView {
                    success: false,
                    latency_ms: latency_ms.max(3000),
                    http_status: None,
                    error_code: Some("timeout".to_string()),
                    message: "model probe timed out after 3s".to_string(),
                }
            } else {
                ModelTestView {
                    success: false,
                    latency_ms,
                    http_status: None,
                    error_code: Some("connect_error".to_string()),
                    message: "upstream connection error".to_string(),
                }
            }
        }
    };

    tracing::info!(
        provider = %target_provider_name,
        model = %name,
        url = %probe_url,
        success = test_view.success,
        latency_ms = test_view.latency_ms,
        "admin model dial-test completed"
    );

    Json(test_view).into_response()
}

#[utoipa::path(get, path = "/api/admin/keys", responses((status = 200, body = [KeyView])))]
pub async fn handle_admin_keys(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };
    let mut views: Vec<KeyView> = Vec::new();
    let pools = state.pools.read();
    for (provider, pool) in pools.iter() {
        let file_keys = file
            .providers
            .get(provider)
            .map(|p| p.keys.clone())
            .unwrap_or_default();
        for (id, priority, weight, key_state) in pool.list_keys() {
            let raw = file_keys
                .iter()
                .find(|k| k.id == id)
                .map(|k| k.api_key.clone())
                .unwrap_or_default();
            let (cooldown_remaining, cooldown_reset_at) = pool.key_cooldown(&id);
            let usage = pool
                .snapshot_keys()
                .into_iter()
                .find(|k| k.id == id)
                .map(|k| {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    k.usage_tracker.estimate_capacity(now_ms, None)
                });
            let disabled_reason = if key_state == ponyllm_core::pool::KeyState::Disabled {
                pool.key_disabled_reason(&id)
            } else {
                None
            };
            let cooldown_reason = pool
                .key_cooldown_reason(&id)
                .map(|r| r.as_str().to_string());
            let error_message = pool.key_error_reason(&id);
            views.push(KeyView {
                provider: provider.clone(),
                id,
                masked_key: ponyllm_core::telemetry::FlightRecorder::sanitize_key(&raw),
                priority,
                weight,
                state: key_state_name(key_state).to_string(),
                cooldown_remaining_secs: cooldown_remaining.map(|d| d.as_secs()),
                cooldown_reset_at: cooldown_reset_at
                    .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                cooldown_reason,
                error_message,
                disabled_reason,
                usage,
            });
        }
    }
    views.sort_by(|a, b| a.provider.cmp(&b.provider).then(a.id.cmp(&b.id)));
    Json(views).into_response()
}

#[utoipa::path(post, path = "/api/admin/keys", request_body = CreateKeyPayload, responses((status = 201, body = CreateKeyResponse)))]
pub async fn handle_admin_create_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateKeyPayload>,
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

    let Some(p_sec) = file.providers.get_mut(&payload.provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("provider '{}' not found", payload.provider), "code": "provider_not_found"}})),
        )
            .into_response();
    };

    let key_id = payload.id.trim().to_string();
    if key_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "key id cannot be empty", "code": "invalid_key_id"}})),
        )
            .into_response();
    }
    if p_sec.keys.iter().any(|k| k.id == key_id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": {"message": format!("key '{key_id}' already exists in provider '{}'", payload.provider), "code": "key_already_exists"}})),
        )
            .into_response();
    }

    let final_priority = payload
        .priority
        .unwrap_or_else(|| p_sec.keys.iter().map(|k| k.priority).max().unwrap_or(0) + 1);
    let final_weight = payload.weight.unwrap_or(10);

    p_sec.keys.push(KeySection {
        id: key_id.clone(),
        api_key: payload.api_key.clone(),
        account_id: None,
        priority: final_priority,
        weight: final_weight,
    });

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(pool) = state.pools.read().get(&payload.provider) {
        let entry = match file.providers.get(&payload.provider) {
            Some(p_sec) => build_pool_entry(
                &state,
                &payload.provider,
                p_sec,
                &KeySection {
                    id: key_id.clone(),
                    api_key: payload.api_key.clone(),
                    account_id: None,
                    priority: final_priority,
                    weight: final_weight,
                },
            ),
            None => ApiKeyEntry::new(&key_id, &payload.api_key, final_priority, final_weight),
        };
        pool.add_key(entry);
    }

    tracing::info!(provider = %payload.provider, key_id = %key_id, "admin created key");

    let mut resp = (
        StatusCode::CREATED,
        Json(CreateKeyResponse {
            provider: payload.provider,
            id: key_id,
            api_key: payload.api_key,
            priority: final_priority,
            weight: final_weight,
            state: "active".to_string(),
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

#[utoipa::path(put, path = "/api/admin/keys/{id}", params(("id" = String, Path)), request_body = UpdateKeyPayload, responses((status = 200, body = KeyView)))]
pub async fn handle_admin_update_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpdateKeyPayload>,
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

    let target_provider_name = if let Some(ref p) = payload.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file
            .providers
            .iter()
            .find(|(_, p_sec)| p_sec.keys.iter().any(|k| k.id == id));
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("key '{id}' not found"), "code": "key_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let (strat, updated_key_sec, all_keys) = {
        let p_sec = file.providers.get_mut(&target_provider_name).unwrap();
        let Some(key_sec) = p_sec.keys.iter_mut().find(|k| k.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("key '{id}' not found in provider '{target_provider_name}'"), "code": "key_not_found"}})),
            )
                .into_response();
        };
        if let Some(p) = payload.priority {
            key_sec.priority = p;
        }
        if let Some(w) = payload.weight {
            key_sec.weight = w;
        }
        (
            parse_pool_strategy(&p_sec.strategy),
            key_sec.clone(),
            p_sec.keys.clone(),
        )
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Hot-rebuild KeyPool with updated keys, inheriting runtime state (disabled_reason, cooldown)
    let old_pool_opt = state.pools.read().get(&target_provider_name).cloned();
    let new_pool = Arc::new(KeyPool::new(&target_provider_name, strat));
    if let Some(p_sec) = file.providers.get(&target_provider_name) {
        for k in &all_keys {
            new_pool.add_key(build_pool_entry(&state, &target_provider_name, p_sec, k));
        }
    } else {
        for k in &all_keys {
            new_pool.add_key(ApiKeyEntry::new(&k.id, &k.api_key, k.priority, k.weight));
        }
    }

    if let Some(old_pool) = old_pool_opt {
        // Hot-rebuild runtime-state inheritance (cooldown + reason +
        // disabled_reason + error_reason): a key edit inside a 3-day
        // eligibility freeze must not revive the account mid-freeze.
        new_pool.inherit_runtime_state(&old_pool);
    }

    state
        .pools
        .write()
        .insert(target_provider_name.clone(), new_pool.clone());

    tracing::info!(provider = %target_provider_name, key_id = %id, priority = updated_key_sec.priority, weight = updated_key_sec.weight, "admin updated key");

    let status = new_pool
        .get_key_status(&id)
        .unwrap_or(ponyllm_core::pool::KeyState::Active);
    let (cooldown_remaining, cooldown_reset_at) = new_pool.key_cooldown(&id);

    let disabled_reason = if status == ponyllm_core::pool::KeyState::Disabled {
        new_pool.key_disabled_reason(&id)
    } else {
        None
    };
    let cooldown_reason = new_pool
        .key_cooldown_reason(&id)
        .map(|r| r.as_str().to_string());
    let error_message = new_pool.key_error_reason(&id);

    let view = KeyView {
        id: updated_key_sec.id,
        provider: target_provider_name,
        masked_key: ponyllm_core::telemetry::FlightRecorder::sanitize_key(&updated_key_sec.api_key),
        priority: updated_key_sec.priority,
        weight: updated_key_sec.weight,
        state: match status {
            ponyllm_core::pool::KeyState::Active => "active".to_string(),
            ponyllm_core::pool::KeyState::CoolingDown => "cooling_down".to_string(),
            ponyllm_core::pool::KeyState::Disabled => "disabled".to_string(),
        },
        cooldown_remaining_secs: cooldown_remaining.map(|d| d.as_secs()),
        cooldown_reset_at: cooldown_reset_at
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
        cooldown_reason,
        error_message,
        disabled_reason,
        usage: None,
    };

    let mut resp = (StatusCode::OK, Json(view)).into_response();
    resp.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{}\"", new_ver)).unwrap(),
    );
    resp
}

#[utoipa::path(delete, path = "/api/admin/keys/{id}", params(("id" = String, Path)), responses((status = 200, body = serde_json::Value)))]
pub async fn handle_admin_delete_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<DeleteKeyQuery>,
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

    let target_provider_name = if let Some(ref p) = query.provider {
        if file.providers.contains_key(p) {
            p.clone()
        } else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": format!("provider '{p}' not found"), "code": "provider_not_found"}})),
            )
                .into_response();
        }
    } else {
        let found = file
            .providers
            .iter()
            .find(|(_, p_sec)| p_sec.keys.iter().any(|k| k.id == id));
        match found {
            Some((p_name, _)) => p_name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"message": format!("key '{id}' not found"), "code": "key_not_found"}})),
                )
                    .into_response();
            }
        }
    };

    let (strat, remaining_keys) = {
        let p_sec = file.providers.get_mut(&target_provider_name).unwrap();
        p_sec.keys.retain(|k| k.id != id);
        (parse_pool_strategy(&p_sec.strategy), p_sec.keys.clone())
    };

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Hot-rebuild KeyPool with remaining keys (P0-4: same Antigravity
    // branching as create-key, never a bare static entry). Runtime state of
    // the surviving keys (cooldown/reason/disabled/error_reason) is inherited
    // too — deleting one key must not revive another account mid-freeze.
    let old_pool_opt = state.pools.read().get(&target_provider_name).cloned();
    let new_pool = Arc::new(KeyPool::new(&target_provider_name, strat));
    if let Some(p_sec) = file.providers.get(&target_provider_name) {
        for k in &remaining_keys {
            new_pool.add_key(build_pool_entry(&state, &target_provider_name, p_sec, k));
        }
    } else {
        for k in &remaining_keys {
            new_pool.add_key(ApiKeyEntry::new(&k.id, &k.api_key, k.priority, k.weight));
        }
    }
    if let Some(old_pool) = old_pool_opt {
        new_pool.inherit_runtime_state(&old_pool);
    }
    state
        .pools
        .write()
        .insert(target_provider_name.clone(), new_pool);

    tracing::info!(provider = %target_provider_name, key_id = %id, "admin deleted key");

    Json(json!({
        "deleted": id,
        "provider": target_provider_name,
        "config_version": new_ver
    }))
    .into_response()
}

#[utoipa::path(post, path = "/api/admin/keys/{id}/test", params(("id" = String, Path)), responses((status = 200, body = KeyTestView)))]
pub async fn handle_admin_test_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = check_admin_write_enabled(&state) {
        return resp;
    }
    let (file, _store_version) = match load_store_config(&state).await {
        Ok((f, ver)) => (f, ver),
        Err(resp) => return resp,
    };

    let found = file.providers.iter().find_map(|(p_name, p_sec)| {
        p_sec
            .keys
            .iter()
            .find(|k| k.id == id)
            .map(|k| (p_name.clone(), p_sec.clone(), k.clone()))
    });

    let Some((p_name, p_sec, key_sec)) = found else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("key '{id}' not found"), "code": "key_not_found"}})),
        )
            .into_response();
    };

    let base_url = p_sec.base_url.clone();
    if key_sec.is_antigravity(p_sec.default_protocol, &p_name) {
        // H2: the agy quota probe POSTs to {base_url}/v1internal:… with a
        // Bearer token — a hostile base_url would exfiltrate it. Gate the
        // endpoint the same way as the OpenAI probe below.
        if let Err(reason) = crate::egress::check_probe_url(&base_url).await {
            return Json(KeyTestView {
                success: false,
                latency_ms: 0,
                http_status: None,
                error_code: Some("egress_blocked".to_string()),
                message: format!("probe target blocked by egress policy: {}", reason),
                quota: None,
                quota_groups: None,
                usage: None,
            })
            .into_response();
        }
        let cred = match key_sec.to_antigravity_credential() {
            Ok(c) => c,
            Err(e) => {
                return Json(KeyTestView {
                    success: false,
                    latency_ms: 0,
                    http_status: None,
                    error_code: Some("invalid_credential".to_string()),
                    message: format!("Invalid Antigravity credential: {}", e),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                })
                .into_response();
            }
        };

        let start = Instant::now();
        // Probe through the provider-effective client (P0-7): OAuth and the
        // data plane must share the egress IP, otherwise Google sees the
        // token minted on one IP and used on another (sharing-theft signal).
        // Reuse in-pool token manager if available to preserve in-flight tokens and rotation hook.
        let pool_mgr = {
            let pools = state.pools.read();
            pools.get(&p_name).and_then(|pool| {
                pool.snapshot_keys()
                    .into_iter()
                    .find(|entry| entry.id == key_sec.id)
                    .and_then(|entry| entry.antigravity_manager())
            })
        };
        let mgr = if let Some(m) = pool_mgr {
            m
        } else {
            let m = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
                &key_sec.id,
                cred,
                state.http_client_for_provider(&p_name),
            ));
            attach_rotation_hook(&state, &p_name, &m);
            m
        };
        let token_res = mgr.get_valid_token().await;
        let latency_ms = start.elapsed().as_millis() as u64;

        let test_view = match token_res {
            Ok(_) => {
                // Desynchronize on-demand quota probes (B5): a fixed probe
                // rhythm is a machine fingerprint; sub-second jitter here
                // costs nothing on a manual/admin path.
                let jitter_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_micros() % 1500)
                    .unwrap_or(0);
                tokio::time::sleep(std::time::Duration::from_millis(jitter_ms as u64)).await;
                // H2 red-team B2: probe through a no-redirect client sharing
                // the pool manager's credentials (same egress IP — P0-7 is
                // preserved because only the redirect policy differs, not the
                // proxy). A hostile base_url that passed the gate above must
                // not 302 to a metadata/private target afterwards.
                let probe_client = state.probe_http_client_for_provider(&p_name);
                let quota_res = mgr
                    .with_client(&probe_client)
                    .fetch_quota(Some(&base_url))
                    .await;
                let (quota_view, quota_groups_view, quota_msg, probe_error_code) = match quota_res {
                    Ok(snapshot) => {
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
                            list.push(AntigravityQuotaItemView {
                                model_id: m.model_id.clone(),
                                remaining_fraction: m.remaining_fraction,
                                reset_time: m.reset_time.map(|t| t.to_rfc3339()),
                                reset_time_beijing: beijing_time,
                                time_until_reset: remaining_desc,
                            });
                        }

                        let groups_view = snapshot.quota_groups.as_ref().map(|groups| {
                            groups
                                .iter()
                                .map(|g| AntigravityQuotaGroupView {
                                    display_name: g.display_name.clone(),
                                    description: g.description.clone(),
                                    buckets: g
                                        .buckets
                                        .iter()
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
                                                        Some(
                                                            bj_dt
                                                                .format("%Y-%m-%d %H:%M:%S")
                                                                .to_string(),
                                                        ),
                                                        Some(diff),
                                                    )
                                                }
                                                None => (None, None),
                                            };
                                            AntigravityQuotaBucketView {
                                                bucket_id: b.bucket_id.clone(),
                                                window: b.window.clone(),
                                                remaining_fraction: b.remaining_fraction,
                                                reset_time: b.reset_time.map(|t| t.to_rfc3339()),
                                                reset_time_beijing: bj_time,
                                                time_until_reset: rem_desc,
                                                display_name: b.display_name.clone(),
                                                description: b.description.clone(),
                                            }
                                        })
                                        .collect(),
                                })
                                .collect()
                        });

                        let has_positive_quota =
                            snapshot.models.values().any(|m| m.remaining_fraction > 0.0);
                        let pools = state.pools.read();
                        if let Some(pool) = pools.get(&p_name) {
                            // Probe quota-group snapshots are read-only
                            // metadata (ADR
                            // `2026-10-04-antigravity-group-quota-aware-scheduling`):
                            // they feed the admin view/hints, not the
                            // family-exhausted ledger. Real upstream 429
                            // writeback is the only family-ledger producer.
                            if let Some(entry) = pool
                                .snapshot_keys()
                                .into_iter()
                                .find(|k| k.id == key_sec.id)
                            {
                                entry.apply_quota_groups(
                                    snapshot.quota_groups.as_deref(),
                                    chrono::Utc::now(),
                                );
                            }
                            if has_positive_quota {
                                // 拨测成功只清**瞬态**冷却（quota/rate_limit/
                                // server）。资格冻结（Eligibility，3 天）只能
                                // 自然到期或被新上游证据替换——quota 端点查的是
                                // 用量快照，无法证明模型服务端点的资格状态；一次
                                // "全部拨测"若把冻结账号集体复活，下一请求整池
                                // 再次撞 403，重演 10-04 打空池事故。
                                let frozen = pool.key_cooldown_reason(&key_sec.id)
                                    == Some(ponyllm_core::pool::entry::CooldownReason::Eligibility);
                                if !frozen {
                                    pool.clear_key_cooldown(&key_sec.id);
                                }
                                let cleared = pool.clear_key_disabled(&key_sec.id);
                                if cleared && !frozen {
                                    tracing::info!(provider = %p_name, key_id = %key_sec.id, "Antigravity probe succeeded with quota; key restored to active");
                                }
                            }
                        }

                        (
                            Some(list),
                            groups_view,
                            format!(
                                "probe ok (quota fetched for {} models)",
                                snapshot.models.len()
                            ),
                            None,
                        )
                    }
                    Err(e) => {
                        // 探针撞到上游 403 时与请求路径同处理（资格类 → 长冷冻
                        // 等）：记录池动作 + 前端用 error_code 区分
                        // `eligibility_frozen`，而不是笼统报 quota_probe_failed。
                        let mut probe_error_code: Option<String> = None;
                        if let ponyllm_core::error::CoreError::UpstreamStatusError {
                            status,
                            body,
                        } = &e
                        {
                            if let Some(pool_err) = ponyllm_core::executor::classify_probe_failure(
                                status.as_u16(),
                                body,
                            ) {
                                // 把确定性 403 类别映射为稳定 error_code，
                                // 而非只特判 eligibility——policy/validation
                                // 同样不能被笼统报成 quota_probe_failed。
                                probe_error_code = Some(match &pool_err {
                                    ponyllm_core::pool::PoolErrorType::AccountEligibility { .. } => {
                                        "eligibility_frozen".to_string()
                                    }
                                    ponyllm_core::pool::PoolErrorType::AccountValidationRequired => {
                                        "account_validation_required".to_string()
                                    }
                                    ponyllm_core::pool::PoolErrorType::PolicyViolation => {
                                        "policy_violation".to_string()
                                    }
                                    _ => "quota_probe_failed".to_string(),
                                });
                                if let Some(pool) = state.pools.read().get(&p_name) {
                                    let preview: String =
                                        format!("{pool_err:?}").chars().take(300).collect();
                                    tracing::warn!(
                                        provider = %p_name,
                                        key_id = %key_sec.id,
                                        status = %status,
                                        error = %preview,
                                        "dial-test probe hit upstream 403; applying the same pool action as the request path"
                                    );
                                    pool.record_error(&key_sec.id, pool_err);
                                }
                            }
                        }
                        (
                            None,
                            None,
                            format!("quota fetch error: {}", e),
                            probe_error_code,
                        )
                    }
                };

                // quota 探测失败不能再包装成成功：否则前端会继续沿用
                // localStorage 里的旧额度快照，把不可用账号画成绿色。
                let quota_failed = quota_view.is_none() && quota_groups_view.is_none();
                let is_validation =
                    ponyllm_core::executor::is_account_validation_required(&quota_msg);
                KeyTestView {
                    success: !quota_failed,
                    latency_ms,
                    http_status: if quota_failed { None } else { Some(200) },
                    error_code: if let Some(c) = probe_error_code {
                        Some(c)
                    } else if is_validation {
                        Some("account_validation_required".to_string())
                    } else if quota_failed {
                        Some("quota_probe_failed".to_string())
                    } else {
                        None
                    },
                    message: quota_msg,
                    quota: quota_view,
                    quota_groups: quota_groups_view,
                    usage: None,
                }
            }
            Err(ponyllm_core::error::CoreError::RefreshSkipped { .. }) => KeyTestView {
                success: false,
                latency_ms,
                http_status: Some(429),
                error_code: Some("lock_busy".to_string()),
                message:
                    "OAuth token refresh lock is currently held by another replica; retry shortly"
                        .to_string(),
                quota: None,
                quota_groups: None,
                usage: None,
            },
            Err(e) => {
                let is_invalid_grant =
                    matches!(&e, ponyllm_core::error::CoreError::AuthInvalid { .. })
                        || e.to_string().to_ascii_lowercase().contains("invalid_grant");
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(401),
                    error_code: Some(if is_invalid_grant {
                        "invalid_grant".to_string()
                    } else {
                        "auth_failed".to_string()
                    }),
                    message: format!("OAuth token refresh failed: {}", e),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            }
        };

        return Json(test_view).into_response();
    }

    // Gemini Developer API: probe `GET {base}/models?pageSize=1` with the static
    // key in `x-goog-api-key`. The generic probe below authenticates with a
    // Bearer token, which Gemini answers 401 — a false-negative dial test.
    if p_sec.default_protocol == Some(UpstreamProtocol::Gemini) {
        let raw_key = key_sec.api_key.clone();
        let probe_url = gemini_models_url(&base_url, 1);
        // H2: resolve-then-check immediately before dialing (see generic path).
        if let Err(reason) = crate::egress::check_probe_url(&probe_url).await {
            return Json(KeyTestView {
                success: false,
                latency_ms: 0,
                http_status: None,
                error_code: Some("egress_blocked".to_string()),
                message: format!("probe target blocked by egress policy: {}", reason),
                quota: None,
                quota_groups: None,
                usage: None,
            })
            .into_response();
        }
        let start = Instant::now();
        // Same provider-effective egress as the data plane (a CN deployment
        // reaches Gemini only through its proxy/egress pool), no redirects.
        let result = state
            .probe_http_client_for_provider(&p_name)
            .get(&probe_url)
            .timeout(std::time::Duration::from_secs(3))
            .header(header::USER_AGENT, "ponyllm-dialtest/0.1")
            .header("x-goog-api-key", raw_key.as_str())
            .send()
            .await;
        let latency_ms = start.elapsed().as_millis() as u64;

        let test_view = match result {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    KeyTestView {
                        success: true,
                        latency_ms,
                        http_status: Some(status.as_u16()),
                        error_code: None,
                        message: "probe ok".to_string(),
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                } else {
                    // Carry the upstream status + body snippet: an API-key
                    // rejection, a quota gate and a region gate are all
                    // non-2xx and must be distinguishable in the console.
                    let snippet = resp
                        .text()
                        .await
                        .map(|b| summarize_upstream_body(&b))
                        .unwrap_or_default();
                    let detail = if snippet.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", snippet)
                    };
                    let (error_code, message) =
                        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                            (
                                "unauthorized",
                                format!("upstream authentication failed{}", detail),
                            )
                        } else if status == StatusCode::TOO_MANY_REQUESTS {
                            ("rate_limited", format!("upstream rate limit exceeded{}", detail))
                        } else {
                            (
                                "upstream_error",
                                format!("upstream returned HTTP {}{}", status.as_u16(), detail),
                            )
                        };
                    KeyTestView {
                        success: false,
                        latency_ms,
                        http_status: Some(status.as_u16()),
                        error_code: Some(error_code.to_string()),
                        message,
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                }
            }
            Err(e) => {
                if e.is_timeout() {
                    KeyTestView {
                        success: false,
                        latency_ms: latency_ms.max(3000),
                        http_status: None,
                        error_code: Some("timeout".to_string()),
                        message: "dial test timed out after 3s".to_string(),
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                } else {
                    KeyTestView {
                        success: false,
                        latency_ms,
                        http_status: None,
                        error_code: Some("connect_error".to_string()),
                        message: "upstream connection error".to_string(),
                        quota: None,
                        quota_groups: None,
                        usage: None,
                    }
                }
            }
        };

        tracing::info!(
            key_id = %id,
            provider = %p_name,
            success = test_view.success,
            latency_ms = test_view.latency_ms,
            "key dial-test executed (gemini)"
        );
        return Json(test_view).into_response();
    }

    let raw_key = key_sec.api_key.clone();
    let is_anthropic = p_sec
        .default_protocol
        .as_ref()
        .map(|p| matches!(p, UpstreamProtocol::Anthropic))
        .unwrap_or(false)
        || base_url.contains("anthropic");

    let probe_url = if let Some(ref chat) = p_sec.chat_url {
        chat.clone()
    } else {
        format!("{}/models", base_url.trim_end_matches('/'))
    };

    // H2: resolve-then-check immediately before dialing (closes the
    // write-time/use-time DNS-rebinding window as far as possible).
    if let Err(reason) = crate::egress::check_probe_url(&probe_url).await {
        return Json(KeyTestView {
            success: false,
            latency_ms: 0,
            http_status: None,
            error_code: Some("egress_blocked".to_string()),
            message: format!("probe target blocked by egress policy: {}", reason),
            quota: None,
            quota_groups: None,
            usage: None,
        })
        .into_response();
    }

    let start = Instant::now();
    // H2: probes use a dedicated no-redirect client: an attacker public URL
    // must not 302 to a metadata/private target after the gate above passed.
    let mut req = crate::egress::probe_http_client()
        .get(&probe_url)
        .timeout(std::time::Duration::from_secs(3))
        .header(header::USER_AGENT, "ponyllm-dialtest/0.1");

    if is_anthropic {
        req = req
            .header("x-api-key", &raw_key)
            .header("anthropic-version", "2023-06-01");
    } else {
        req = req.header(header::AUTHORIZATION, format!("Bearer {}", raw_key));
    }

    let result = req.send().await;
    let elapsed = start.elapsed();
    let latency_ms = elapsed.as_millis() as u64;

    let test_view = match result {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                KeyTestView {
                    success: true,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: None,
                    message: "probe ok".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("unauthorized".to_string()),
                    message: "upstream authentication failed".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("rate_limited".to_string()),
                    message: "upstream rate limit exceeded".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: Some(status.as_u16()),
                    error_code: Some("upstream_error".to_string()),
                    message: format!("upstream returned HTTP {}", status.as_u16()),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            }
        }
        Err(e) => {
            if e.is_timeout() {
                KeyTestView {
                    success: false,
                    latency_ms: latency_ms.max(3000),
                    http_status: None,
                    error_code: Some("timeout".to_string()),
                    message: "dial test timed out after 3s".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            } else {
                KeyTestView {
                    success: false,
                    latency_ms,
                    http_status: None,
                    error_code: Some("connect_error".to_string()),
                    message: "upstream connection error".to_string(),
                    quota: None,
                    quota_groups: None,
                    usage: None,
                }
            }
        }
    };

    let mut test_view = test_view;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let current_fraction = test_view
        .quota_groups
        .as_ref()
        .and_then(|groups| {
            for g in groups {
                for b in &g.buckets {
                    if b.window.eq_ignore_ascii_case("5h") || b.bucket_id.contains("5h") {
                        return Some(b.remaining_fraction);
                    }
                }
            }
            None
        })
        .or_else(|| {
            test_view
                .quota
                .as_ref()
                .and_then(|items| items.first().map(|m| m.remaining_fraction))
        });

    let weekly_fraction = test_view.quota_groups.as_ref().and_then(|groups| {
        for g in groups {
            for b in &g.buckets {
                let win = b.window.to_lowercase();
                let b_id = b.bucket_id.to_lowercase();
                let b_desc = b.description.as_deref().unwrap_or("").to_lowercase();
                let b_disp = b.display_name.as_deref().unwrap_or("").to_lowercase();
                if win == "weekly"
                    || b_id.contains("week")
                    || b_desc.contains("week")
                    || b_disp.contains("周")
                    || b_id.contains("7d")
                {
                    return Some(b.remaining_fraction);
                }
            }
        }
        None
    });

    if let Some(pool) = state.pools.read().get(&p_name) {
        if let Some(entry) = pool.snapshot_keys().into_iter().find(|k| k.id == id) {
            if let Some(frac) = current_fraction {
                entry.usage_tracker.observe_upstream_probe_dual(
                    now_ms,
                    Some(frac),
                    weekly_fraction,
                );
            }
            test_view.usage = Some(entry.usage_tracker.estimate_capacity_dual(
                now_ms,
                current_fraction,
                weekly_fraction,
            ));
        }
    }

    tracing::info!(
        key_id = %id,
        provider = %p_name,
        success = test_view.success,
        latency_ms = test_view.latency_ms,
        "key dial-test executed"
    );

    Json(test_view).into_response()
}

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
fn validate_aggregate_models(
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
fn gateway_key_view(e: &ponyllm_config::GatewayKeyEntry, config_version: u64) -> GatewayKeyView {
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

fn user_view(e: &ponyllm_config::UserEntry, used_tokens: u64, config_version: u64) -> UserView {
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

fn parse_gateway_scope(raw: &str) -> Option<KeyScope> {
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
    };

    file.gateway.users.push(user_entry.clone());
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Mirror to memory
    state.user_tracker.upsert_user(user_entry.clone());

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

    if let Some(n) = payload.name {
        file.gateway.users[idx].name = n.trim().to_string();
    }
    if let Some(e) = payload.enabled {
        file.gateway.users[idx].enabled = e;
    }
    if let Some(am) = payload.allowed_models {
        file.gateway.users[idx].allowed_models = Some(am);
    }
    if let Some(mt) = payload.max_tokens {
        file.gateway.users[idx].max_tokens = Some(mt);
    }

    let updated = file.gateway.users[idx].clone();
    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Mirror to memory
    state.user_tracker.upsert_user(updated.clone());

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

    let pos = file.gateway.users.iter().position(|u| u.id == user_id);
    let Some(idx) = pos else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": format!("user '{user_id}' not found"), "code": "user_not_found"}})),
        )
            .into_response();
    };
    let removed = file.gateway.users.remove(idx);

    // Cascade delete any gateway keys associated with this user
    let cascade_key_ids: Vec<String> = file
        .gateway
        .gateway_keys
        .iter()
        .filter(|k| k.user_id.as_deref() == Some(&user_id))
        .map(|k| k.id.clone())
        .collect();
    file.gateway
        .gateway_keys
        .retain(|k| k.user_id.as_deref() != Some(&user_id));

    let new_ver = match save_store_config(&state, &mut file, &store_version).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Mirror to memory
    state.user_tracker.remove_user(&user_id);
    for kid in &cascade_key_ids {
        state.token_tracker.remove(kid);
    }
    {
        let mut cfg = state.config.write();
        cfg.users.retain(|u| u.id != user_id);
        cfg.gateway_keys.retain(|k| k.user_id.as_deref() != Some(&user_id));
    }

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

    state.user_tracker.reset_usage(&user_id);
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

fn uuid_simple() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn escape_html(s: &str) -> String {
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

fn escape_json_for_html_script(s: &str) -> String {
    s.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

fn render_oauth_callback_html(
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

async fn measure_proxy_latency(proxy_url: &str) -> Option<u64> {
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
fn resolve_antigravity_redirect_uri(inferred: Option<String>, payload: Option<String>) -> String {
    inferred.or(payload).unwrap_or_else(|| {
        format!(
            "http://localhost:{}/oauth2callback",
            ponyllm_core::pool::DEFAULT_ANTIGRAVITY_OAUTH_REDIRECT_PORT
        )
    })
}

fn reject_invalid_redirect_uri(msg: String) -> axum::response::Response {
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
fn upstream_models_url(base_url: &str) -> String {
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
fn gemini_models_url(base_url: &str, page_size: u32) -> String {
    let trimmed = base_url.trim_end_matches('/');
    let base = trimmed.strip_suffix("/models").unwrap_or(trimmed);
    format!("{base}/models?pageSize={page_size}")
}

/// Single-line, char-boundary-safe snippet of an upstream error body for admin
/// views: at most 200 chars (never panics on multi-byte UTF-8, never echoes
/// newlines into a toast).
fn summarize_upstream_body(body: &str) -> String {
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
    use axum::routing::{get, post, put};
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

#[cfg(test)]
mod antigravity_redirect_uri_tests {
    use super::validate_antigravity_redirect_uri;

    #[test]
    fn loopback_localhost_any_port_ok() {
        assert!(validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback").is_ok());
        assert!(validate_antigravity_redirect_uri("http://localhost:8080/oauth2callback").is_ok());
        assert!(validate_antigravity_redirect_uri("http://127.0.0.1:51121/oauth2callback").is_ok());
        assert!(
            validate_antigravity_redirect_uri("https://localhost:51121/oauth2callback").is_ok()
        );
    }

    #[test]
    fn public_domain_rejected_with_actionable_message() {
        let err = validate_antigravity_redirect_uri("https://tokens.ponyjob.top/oauth2callback")
            .unwrap_err();
        assert!(
            err.contains("localhost"),
            "msg must guide to loopback: {err}"
        );
        let err2 = validate_antigravity_redirect_uri("https://evil.example.com/oauth2callback")
            .unwrap_err();
        assert!(err2.contains("localhost"));
    }

    #[test]
    fn wrong_path_or_extra_params_rejected() {
        assert!(validate_antigravity_redirect_uri("http://localhost:51121/").is_err());
        assert!(validate_antigravity_redirect_uri("http://localhost:51121/other").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback?extra=1")
                .is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback#frag")
                .is_err()
        );
        assert!(validate_antigravity_redirect_uri("http://evil.com/oauth2callback").is_err());
        assert!(validate_antigravity_redirect_uri("not-a-url").is_err());
    }

    #[test]
    fn non_canonical_or_userinfo_forms_rejected() {
        // Everything here passes a naive host/path check but would reach Google
        // in a form Google never registered → must fail with our message.
        assert!(validate_antigravity_redirect_uri(
            "http://evil.com@localhost:51121/oauth2callback"
        )
        .is_err());
        assert!(validate_antigravity_redirect_uri(
            "http://localhost:51121/oauth2callback/../oauth2callback"
        )
        .is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback ").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri(" http://localhost:51121/oauth2callback").is_err()
        );
        assert!(validate_antigravity_redirect_uri("http://localhost:0/oauth2callback").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://LOCALHOST:51121/oauth2callback").is_err()
        );
        assert!(validate_antigravity_redirect_uri("ftp://localhost:51121/oauth2callback").is_err());
        assert!(validate_antigravity_redirect_uri("javascript:alert(1)").is_err());
        assert!(validate_antigravity_redirect_uri("data:text/html,evil").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost.evil.com/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://attacker.com#localhost/oauth2callback")
                .is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://127.0.0.2:51121/oauth2callback").is_err()
        );
        assert!(validate_antigravity_redirect_uri("http://[::1]:51121/oauth2callback").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost:65536/oauth2callback").is_err()
        );
        // Hexadecimal / Octal IP representations and special symbol obfuscation
        assert!(
            validate_antigravity_redirect_uri("http://0x7f.0.0.1:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://0177.0.0.1:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://2130706433:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://0x7f000001:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://localhost%00:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://localhost%20:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://127.0.0.1%2f@evil.com/oauth2callback")
                .is_err()
        );
    }

    #[test]
    fn pasted_callback_uri_wins_over_payload() {
        use super::resolve_antigravity_redirect_uri;
        // CLI/gateway may have used a non-default loopback port; the pasted URL
        // is what Google bound the code to, so it must drive the exchange.
        assert_eq!(
            resolve_antigravity_redirect_uri(
                Some("http://localhost:51122/oauth2callback".to_string()),
                Some("http://localhost:51121/oauth2callback".to_string()),
            ),
            "http://localhost:51122/oauth2callback"
        );
        assert_eq!(
            resolve_antigravity_redirect_uri(
                None,
                Some("http://localhost:8080/oauth2callback".to_string())
            ),
            "http://localhost:8080/oauth2callback"
        );
        assert_eq!(
            resolve_antigravity_redirect_uri(None, None),
            "http://localhost:51121/oauth2callback"
        );
    }
}

#[cfg(test)]
mod pool_strategy_tests {
    use super::parse_pool_strategy;
    use ponyllm_core::pool::RoutingStrategy;

    #[test]
    fn explicit_round_robin_maps_to_round_robin() {
        // Guard the opt-out: deleting the RR arm must turn this red.
        assert_eq!(
            parse_pool_strategy("round_robin"),
            RoutingStrategy::RoundRobin
        );
        // Normalization matches the CLI serve path (keep in sync).
        assert_eq!(
            parse_pool_strategy(" Round_Robin "),
            RoutingStrategy::RoundRobin
        );
        assert_eq!(
            parse_pool_strategy("ROUND_ROBIN"),
            RoutingStrategy::RoundRobin
        );
    }

    #[test]
    fn priority_and_weighted_aliases() {
        assert_eq!(parse_pool_strategy("priority"), RoutingStrategy::Priority);
        assert_eq!(
            parse_pool_strategy("weighted"),
            RoutingStrategy::WeightedRoundRobin
        );
        assert_eq!(
            parse_pool_strategy("weighted_round_robin"),
            RoutingStrategy::WeightedRoundRobin
        );
    }

    #[test]
    fn unknown_and_empty_fall_back_to_sticky_priority() {
        // Sticky default: typos pin to the primary key (with a warn),
        // never silently rotate.
        assert_eq!(parse_pool_strategy(""), RoutingStrategy::Priority);
        assert_eq!(
            parse_pool_strategy("round-robin"),
            RoutingStrategy::Priority
        );
        assert_eq!(parse_pool_strategy("random"), RoutingStrategy::Priority);
    }
}

#[cfg(test)]
mod b021_store_degraded_response_tests {
    use super::store_degraded_response;

    #[test]
    fn degraded_response_is_503_with_retry_after() {
        let resp = store_degraded_response();
        let status = resp.status();
        let headers = resp.headers();
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            headers.get(axum::http::header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }
}
