//! Built-in Antigravity (Google CloudCode) subscription plugin.
//!
//! Decouples Antigravity's OAuth header formatting, 5h/weekly quota-window
//! snapshot conversion, and 403 eligibility / validation error classification
//! behind the orthogonal `ponyllm-plugin-sdk` traits.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ponyllm_core::pool::antigravity::{
    QuotaSummaryGroup, ANTIGRAVITY_GOOG_API_CLIENT, ANTIGRAVITY_USER_AGENT,
    DEFAULT_ANTIGRAVITY_ENDPOINT,
};
use ponyllm_plugin_sdk::{
    AuthCredential, AuthProvider, AuthResolveRequest, ConfigFieldType, ConfigTier,
    PluginCapability, PluginConfigField, PluginError, PluginErrorClassification, PluginKind,
    PluginManifest, PluginModelEntry, PluginResult, ProviderPlugin, QuotaProbe, QuotaSnapshot,
    QuotaWindowSnapshot, UpstreamTransport, PLUGIN_API_VERSION,
};

pub const ANTIGRAVITY_PLUGIN_ID: &str = "antigravity";

pub(crate) fn parse_retry_after_secs(headers: &[(String, String)]) -> Option<u64> {
    headers.iter().find_map(|(k, v)| {
        if k.eq_ignore_ascii_case("retry-after") {
            v.trim().parse::<u64>().ok()
        } else {
            None
        }
    })
}

pub(crate) fn validate_header_secret<'a>(
    raw: Option<&'a str>,
    context: &str,
) -> PluginResult<&'a str> {
    let val = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PluginError::Auth(format!("{context} missing credential")))?;
    if val.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(PluginError::SecurityRejected(format!(
            "{context} contains forbidden header control characters"
        )));
    }
    Ok(val)
}

pub struct AntigravityBuiltinPlugin {
    manifest: PluginManifest,
}

impl AntigravityBuiltinPlugin {
    pub fn new() -> Self {
        Self {
            manifest: PluginManifest {
                id: ANTIGRAVITY_PLUGIN_ID.to_string(),
                display_name: "Antigravity (Google CloudCode)".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                api_version: PLUGIN_API_VERSION.to_string(),
                kind: PluginKind::Builtin,
                description: "Google CloudCode subscription OAuth, 5h/weekly quota windows, and eligibility classification.".to_string(),
                capabilities: vec![
                    PluginCapability::Auth,
                    PluginCapability::QuotaProbe,
                    PluginCapability::ModelCatalog,
                    PluginCapability::ErrorClassifier,
                ],
                default_protocol: Some("antigravity".to_string()),
                supports_data_plane: false,
                config_fields: vec![
                    PluginConfigField {
                        key: "project_id".into(),
                        title: "Cloud Project ID".into(),
                        description: "Optional CloudCode project override".into(),
                        field_type: ConfigFieldType::String,
                        tier: ConfigTier::Warm,
                        required: false,
                        secret: false,
                        default: None,
                        enum_values: vec![],
                        min: None,
                        max: None,
                    },
                    PluginConfigField {
                        key: "endpoint".into(),
                        title: "Upstream Endpoint".into(),
                        description: "Override default CloudCode API endpoint".into(),
                        field_type: ConfigFieldType::String,
                        tier: ConfigTier::Cold,
                        required: false,
                        secret: false,
                        default: Some(serde_json::json!(DEFAULT_ANTIGRAVITY_ENDPOINT)),
                        enum_values: vec![],
                        min: None,
                        max: None,
                    },
                ],
            },
        }
    }

    /// Convert core `QuotaSummaryGroup` entries into a standardized [`QuotaSnapshot`].
    pub fn snapshot_from_groups(
        account_id: &str,
        groups: &[QuotaSummaryGroup],
        eligible: bool,
        ineligible_reason: Option<String>,
        now: DateTime<Utc>,
    ) -> QuotaSnapshot {
        let mut windows = Vec::new();
        for g in groups {
            for b in &g.buckets {
                let remaining = if b.remaining_fraction.is_finite() {
                    b.remaining_fraction.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let is_weekly = b.window.to_ascii_lowercase().contains("week")
                    || b.bucket_id.to_ascii_lowercase().contains("week");
                let label = b
                    .display_name
                    .clone()
                    .unwrap_or_else(|| format!("{} ({})", g.display_name, b.window));
                windows.push(QuotaWindowSnapshot {
                    window_id: b.bucket_id.clone(),
                    label,
                    remaining_fraction: remaining,
                    resets_at: b.reset_time,
                    window_duration_secs: Some(if is_weekly { 7 * 24 * 3600 } else { 5 * 3600 }),
                    exhausted: remaining <= 0.0,
                    captured_at: now,
                });
            }
        }
        QuotaSnapshot {
            account_id: account_id.to_string(),
            windows,
            eligible,
            ineligible_reason,
            probed_at: now,
        }
    }
}

impl Default for AntigravityBuiltinPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AuthProvider for AntigravityBuiltinPlugin {
    async fn resolve_credential(&self, req: &AuthResolveRequest) -> PluginResult<AuthCredential> {
        let token = validate_header_secret(
            req.secret_material.as_deref(),
            &format!("antigravity account '{}'", req.account_id),
        )?;
        Ok(AuthCredential {
            headers: vec![
                ("Authorization".to_string(), format!("Bearer {token}")),
                ("User-Agent".to_string(), ANTIGRAVITY_USER_AGENT.to_string()),
                (
                    "x-goog-api-client".to_string(),
                    ANTIGRAVITY_GOOG_API_CLIENT.to_string(),
                ),
            ],
            expires_at: None,
            account_hint: Some(req.account_id.clone()),
        })
    }
}

#[async_trait]
impl QuotaProbe for AntigravityBuiltinPlugin {
    async fn probe_quota(
        &self,
        account_id: &str,
        _credential: &AuthCredential,
        config: &serde_json::Value,
    ) -> PluginResult<QuotaSnapshot> {
        let raw_groups = config.get("quota_groups").ok_or_else(|| {
            PluginError::Quota(format!(
                "antigravity account '{account_id}' missing quota_groups payload"
            ))
        })?;
        let groups: Vec<QuotaSummaryGroup> = serde_json::from_value(raw_groups.clone())
            .map_err(|e| PluginError::Quota(format!("invalid quota_groups payload: {e}")))?;
        let eligible = config
            .get("eligible")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let reason = config
            .get("ineligible_reason")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Ok(Self::snapshot_from_groups(
            account_id,
            &groups,
            eligible,
            reason,
            Utc::now(),
        ))
    }
}

#[async_trait]
impl UpstreamTransport for AntigravityBuiltinPlugin {
    fn classify_error(
        &self,
        status: u16,
        body: &str,
        headers: &[(String, String)],
    ) -> Option<PluginErrorClassification> {
        let lower = body.to_ascii_lowercase();
        if status == 403 {
            // Eligibility MUST precede validation_required (aligns with executor/upstream/classify.rs):
            // a 403 carrying both account-ineligibility wording and VALIDATION_REQUIRED is a
            // self-healing multi-day freeze, not permanent isolation.
            if lower.contains("your current account is not eligible")
                || lower.contains("restricted_age")
            {
                return Some(PluginErrorClassification::AccountEligibility {
                    reason: Some("account not eligible for CloudCode product".to_string()),
                });
            }
            if lower.contains("validation_required")
                || lower.contains("validationrequired")
                || lower.contains("verify your account")
            {
                return Some(PluginErrorClassification::AccountValidationRequired);
            }
            if lower.contains("terms of service") || lower.contains("account has been disabled") {
                return Some(PluginErrorClassification::PolicyViolation);
            }
        }
        if status == 429 {
            let is_transient_rate_limit = lower.contains("rate_limit")
                || lower.contains("requests per minute")
                || lower.contains("tokens per minute")
                || lower.contains("too many requests");
            if !is_transient_rate_limit
                && (lower.contains("quota") || lower.contains("resource_exhausted"))
            {
                return Some(PluginErrorClassification::QuotaExhausted {
                    retry_after_secs: parse_retry_after_secs(headers),
                });
            }
        }
        None
    }
}

#[async_trait]
impl ProviderPlugin for AntigravityBuiltinPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn auth(&self) -> Option<&dyn AuthProvider> {
        Some(self)
    }

    fn quota(&self) -> Option<&dyn QuotaProbe> {
        Some(self)
    }

    fn transport(&self) -> Option<&dyn UpstreamTransport> {
        Some(self)
    }

    async fn list_models(&self, _config: &serde_json::Value) -> PluginResult<Vec<PluginModelEntry>> {
        Ok(vec![
            PluginModelEntry {
                id: "gemini-2.5-pro".into(),
                display_name: Some("Gemini 2.5 Pro (CloudCode)".into()),
                protocol: Some("antigravity".into()),
                context_window: Some(1_000_000),
            },
            PluginModelEntry {
                id: "claude-sonnet-4-5".into(),
                display_name: Some("Claude Sonnet 4.5 (CloudCode)".into()),
                protocol: Some("antigravity".into()),
                context_window: Some(200_000),
            },
        ])
    }
}
