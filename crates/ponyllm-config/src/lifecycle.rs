use serde::{Deserialize, Serialize};

fn default_expiry_grace_hours() -> u64 {
    24
}
fn default_expiry_reap_interval_mins() -> u64 {
    15
}
fn default_probe_enabled() -> bool {
    true
}
fn default_probe_interval_hours() -> u64 {
    6
}
fn default_probe_skip_if_active_within_hours() -> u64 {
    4
}
fn default_probe_max_concurrency() -> usize {
    2
}
fn default_probe_inactive_threshold() -> u32 {
    2
}

/// Global model lifecycle governance configuration (`[model_lifecycle]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelLifecycleConfig {
    /// Grace window (hours) after `expires_at` before the background reaper
    /// physically removes the model from persisted config. Default: 24h.
    #[serde(default = "default_expiry_grace_hours")]
    pub expiry_grace_hours: u64,
    /// Background expiry reaper scan interval in minutes. Default: 15m.
    #[serde(default = "default_expiry_reap_interval_mins")]
    pub expiry_reap_interval_mins: u64,
    /// Whether to cascade-delete a provider when its last model is reaped. Default: false.
    #[serde(default)]
    pub cascade_delete_empty_provider: bool,
    /// Whether background all-model liveness probing is enabled. Default: true.
    #[serde(default = "default_probe_enabled")]
    pub probe_enabled: bool,
    /// Interval (hours) between full-fleet liveness sweeps (clamped to 2..=24). Default: 6h (4x/day).
    #[serde(default = "default_probe_interval_hours")]
    pub probe_interval_hours: u64,
    /// Skip active probe if the model served a real HTTP 200 within this window (hours). Default: 4h.
    #[serde(default = "default_probe_skip_if_active_within_hours")]
    pub probe_skip_if_active_within_hours: u64,
    /// Maximum concurrent model probes per sweep. Default: 2.
    #[serde(default = "default_probe_max_concurrency")]
    pub probe_max_concurrency: usize,
    /// Consecutive transient failures required to transition to `inactive`. Default: 2.
    #[serde(default = "default_probe_inactive_threshold")]
    pub probe_inactive_threshold: u32,
}

impl Default for ModelLifecycleConfig {
    fn default() -> Self {
        Self {
            expiry_grace_hours: default_expiry_grace_hours(),
            expiry_reap_interval_mins: default_expiry_reap_interval_mins(),
            cascade_delete_empty_provider: false,
            probe_enabled: default_probe_enabled(),
            probe_interval_hours: default_probe_interval_hours(),
            probe_skip_if_active_within_hours: default_probe_skip_if_active_within_hours(),
            probe_max_concurrency: default_probe_max_concurrency(),
            probe_inactive_threshold: default_probe_inactive_threshold(),
        }
    }
}

/// Parse an RFC 3339 timestamp string into UTC `DateTime`.
pub fn parse_expires_at(raw: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("expires_at cannot be empty".to_string());
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| format!("invalid RFC 3339 timestamp '{}': {}", trimmed, e))
}

/// Validate and normalize an RFC 3339 timestamp into canonical UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn normalize_expires_at(raw: &str) -> Result<String, String> {
    let dt = parse_expires_at(raw)?;
    Ok(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Return true iff `expires_at` is a valid RFC 3339 timestamp and `<= now`.
pub fn is_expires_at_expired(expires_at: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> bool {
    match expires_at {
        Some(raw) => parse_expires_at(raw).map(|dt| dt <= now).unwrap_or(false),
        None => false,
    }
}

