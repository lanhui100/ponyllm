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
    pub max_output: String,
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
    /// Optional RFC 3339 UTC expiration timestamp (`None` = never expires).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Computed flag: true when `expires_at` is set and `<= now`.
    #[serde(default)]
    pub is_expired: bool,
    /// Optional lifecycle provenance/source note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_note: Option<String>,
    /// Latest scheduled or manual liveness probe status (`None` if never probed or seen).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<crate::model_liveness::ModelLivenessView>,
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

pub(super) fn default_true_bool() -> bool {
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

pub(super) fn default_model_str() -> String {
    "default".to_string()
}

/// Patch-field deserializer distinguishing an explicit JSON `null` from an
/// absent key: `Some(None)` = present-but-null (clears), `None` = absent
/// (leave untouched). Required because serde's default `Option<T>` handling
/// maps both missing and `null` to `None`, which cannot express "clear".
pub(super) fn deserialize_optional_rate_limits<'de, D>(
    deserializer: D,
) -> Result<Option<Option<AdminRateLimits>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<AdminRateLimits>::deserialize(deserializer)?))
}
pub(super) fn default_strategy_str() -> String {
    "priority".to_string()
}
pub(super) fn default_billing_mode_str() -> String {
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
    /// Optional RFC 3339 UTC expiration timestamp (`None` = never expires).
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Optional lifecycle provenance/source note.
    #[serde(default)]
    pub lifecycle_note: Option<String>,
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
    /// Optional RFC 3339 UTC expiration timestamp (`None` = never expires).
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Optional lifecycle provenance/source note.
    #[serde(default)]
    pub lifecycle_note: Option<String>,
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

