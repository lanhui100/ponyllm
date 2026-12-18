//! Error types and standardized upstream error classifications for plugins.

use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;
use utoipa::ToSchema;

/// Result alias for plugin operations.
pub type PluginResult<T> = std::result::Result<T, PluginError>;

/// Errors returned by plugin registration, lifecycle, or invocation operations.
#[derive(Debug, Error)]
pub enum PluginError {
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),

    #[error("plugin '{0}' already registered")]
    AlreadyRegistered(String),

    #[error("plugin '{0}' not found")]
    NotFound(String),

    #[error("plugin '{0}' is disabled")]
    Disabled(String),

    #[error("incompatible plugin api version '{actual}', host supports '{expected}'")]
    IncompatibleApiVersion { actual: String, expected: String },

    #[error("plugin capability unsupported: {0}")]
    Unsupported(String),

    #[error("plugin auth error: {0}")]
    Auth(String),

    #[error("plugin quota probe error: {0}")]
    Quota(String),

    #[error("plugin transport error: {0}")]
    Transport(String),

    #[error("plugin security policy rejected request: {0}")]
    SecurityRejected(String),

    #[error("plugin timeout after {0}ms")]
    Timeout(u64),

    #[error("plugin internal error: {0}")]
    Internal(String),
}

/// Standardized upstream failure classification emitted by a plugin's
/// `UpstreamTransport::classify_error` hook so `ponyllm-core` can apply
/// uniform cooldowns, freezes, and failover without provider-specific branches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginErrorClassification {
    /// Transient sliding-window rate limit (RPM/TPM/concurrency).
    RateLimit {
        #[serde(default)]
        retry_after_secs: Option<u64>,
    },
    /// Quota or balance exhausted (cools down until reset, never permanently disables).
    QuotaExhausted {
        #[serde(default)]
        retry_after_secs: Option<u64>,
    },
    /// Invalid or revoked authentication credential.
    AuthInvalid {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Content or usage policy violation (do not blame key health).
    PolicyViolation,
    /// Account requires manual human validation (e.g. 403 VALIDATION_REQUIRED).
    AccountValidationRequired,
    /// Account lacks product/plan eligibility (long multi-day freeze).
    AccountEligibility {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Upstream 5xx server fault.
    ServerError,
    /// Upstream network / transport failure.
    NetworkError,
    /// Explicit passthrough to client without retrying or cooling down the key.
    ForcePass,
}

impl PluginErrorClassification {
    /// Convert optional `retry_after_secs` into a [`Duration`].
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimit { retry_after_secs } | Self::QuotaExhausted { retry_after_secs } => {
                retry_after_secs.map(Duration::from_secs)
            }
            _ => None,
        }
    }
}
