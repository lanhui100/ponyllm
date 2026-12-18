//! Configurable HTTP status retry/passthrough policy (P1-1).
//!
//! Allows global (`[gateway]`) and per-provider (`[providers.<name>]`) overrides for:
//! - `pass_codes`: HTTP 4xx/5xx status codes returned directly to the client without
//!   retrying or cooling down keys/egress (takes precedence over `retry_codes`).
//! - `retry_codes`: HTTP 4xx/5xx status codes forced to retry/failover even when they
//!   would otherwise fast-fail as non-retryable client errors (e.g. 400, 404, 408, 422).
//! - `max_retries`: per-provider retry/attempt cap override (`Some(0)` = single attempt,
//!   no retries; `None` = inherit global `GatewayConfig.max_retries`).
//!
//! When neither `pass_codes` nor `retry_codes` matches a status code, evaluation returns
//! [`RetryCodeDecision::Default`] so PonyLLM's existing 429/401/403/402/5xx handling is
//! preserved verbatim.

use serde::{Deserialize, Serialize};

/// Global or per-provider retry/passthrough rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicyConfig {
    /// HTTP 4xx/5xx status codes forced to retry/failover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_codes: Vec<u16>,
    /// HTTP 4xx/5xx status codes passed straight through to the client without retry or cooldown.
    /// Takes precedence over `retry_codes` if a code appears in both lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_codes: Vec<u16>,
    /// Optional per-provider override for maximum attempts (`Some(0)` or `Some(1)` = 1 attempt,
    /// no retries). `None` inherits the gateway default `max_retries`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<usize>,
}

/// Outcome of evaluating a status code against a [`RetryPolicyConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryCodeDecision {
    /// Return the upstream HTTP status and body directly to the caller without retrying
    /// or recording key/egress cooldowns.
    ForcePass,
    /// Treat this status code as a transient retryable error (failover / backoff retry).
    ForceRetry,
    /// No explicit override configured; fall through to PonyLLM's built-in classifier.
    Default,
}

impl RetryPolicyConfig {
    /// Returns true when no overrides are configured.
    pub fn is_empty(&self) -> bool {
        self.retry_codes.is_empty() && self.pass_codes.is_empty() && self.max_retries.is_none()
    }

    /// Evaluate an upstream HTTP status code against this policy.
    ///
    /// Non-error status codes (outside `400..=599`) always return [`RetryCodeDecision::Default`]
    /// so misconfigured rules can never retry `2xx`/`3xx` responses.
    /// `pass_codes` always takes precedence over `retry_codes`.
    pub fn evaluate(&self, status_code: u16) -> RetryCodeDecision {
        if !(400..=599).contains(&status_code) {
            return RetryCodeDecision::Default;
        }
        if self.pass_codes.contains(&status_code) {
            return RetryCodeDecision::ForcePass;
        }
        if self.retry_codes.contains(&status_code) {
            return RetryCodeDecision::ForceRetry;
        }
        RetryCodeDecision::Default
    }

    /// Merge a per-provider policy over global `[gateway]` defaults.
    ///
    /// - Non-empty provider `retry_codes` replaces global `retry_codes`; empty inherits global.
    /// - Non-empty provider `pass_codes` replaces global `pass_codes`; empty inherits global.
    /// - Provider `max_retries` overrides global when `Some(_)`; `None` keeps `None` so the
    ///   executor uses its legacy `global_max_retries.max(pool_len)` calculation.
    pub fn merged_with_global(
        provider: Option<&Self>,
        global_retry_codes: &[u16],
        global_pass_codes: &[u16],
    ) -> Self {
        match provider {
            Some(p) => Self {
                retry_codes: if p.retry_codes.is_empty() {
                    global_retry_codes.to_vec()
                } else {
                    p.retry_codes.clone()
                },
                pass_codes: if p.pass_codes.is_empty() {
                    global_pass_codes.to_vec()
                } else {
                    p.pass_codes.clone()
                },
                max_retries: p.max_retries,
            },
            None => Self {
                retry_codes: global_retry_codes.to_vec(),
                pass_codes: global_pass_codes.to_vec(),
                max_retries: None,
            },
        }
    }

    /// Compute effective maximum attempts for an [`super::UpstreamExecutor`].
    ///
    /// When `self.max_retries` is explicitly set on the policy (provider override), cap
    /// attempts directly to `n.max(1)` (capped at 32 for safety). Otherwise preserve the
    /// legacy `executor_max_retries.max(pool_key_count).max(1)` behavior.
    pub fn effective_max_attempts(&self, executor_max_retries: usize, pool_key_count: usize) -> usize {
        const MAX_PROVIDER_ATTEMPTS_CAP: usize = 32;
        if let Some(override_max) = self.max_retries {
            override_max.clamp(1, MAX_PROVIDER_ATTEMPTS_CAP)
        } else {
            executor_max_retries.max(pool_key_count).max(1)
        }
    }
}


/// Transient-retry backoff for **singleton** pools only: when the sole key
/// survives `record_error` still `Active` (singleton 429 via
/// `record_transient_failure`, or sub-threshold 5xx/network/retry_codes),
/// allow the same key to be retried within this request instead of failing
/// with `NoAvailableKey` after one attempt.
pub(super) fn transient_retry_delay(
    pool: &crate::pool::KeyPool,
    key_id: &str,
    attempt: usize,
    max_attempts: usize,
    retry_after: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    if attempt + 1 >= max_attempts {
        return None;
    }
    if pool.total_key_count() != 1 {
        return None;
    }
    if pool.get_key_status(key_id) != Some(crate::pool::KeyState::Active) {
        return None;
    }
    let base = retry_after.map(|d| d.min(std::time::Duration::from_secs(5)));
    Some(base.unwrap_or(std::time::Duration::from_millis(1200)))
}

/// Pool-level failover backoff for **multi-key** pools: after a 429 records
/// an error on one key, pause briefly before switching to the next key so a
/// per-minute window shared across the account's keys is not swept in
/// milliseconds.
pub(super) fn pool_failover_backoff(pool: &crate::pool::KeyPool) -> Option<std::time::Duration> {
    if pool.total_key_count() <= 1 {
        return None;
    }
    Some(
        pool.earliest_unlock()
            .map(|d| d.min(std::time::Duration::from_secs(2)))
            .unwrap_or(std::time::Duration::from_millis(1200)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_codes_take_precedence_over_retry_codes() {
        let policy = RetryPolicyConfig {
            retry_codes: vec![400, 429, 502],
            pass_codes: vec![429],
            max_retries: None,
        };
        assert_eq!(policy.evaluate(429), RetryCodeDecision::ForcePass);
        assert_eq!(policy.evaluate(400), RetryCodeDecision::ForceRetry);
        assert_eq!(policy.evaluate(502), RetryCodeDecision::ForceRetry);
        assert_eq!(policy.evaluate(503), RetryCodeDecision::Default);
    }

    #[test]
    fn non_error_status_codes_are_never_overridden() {
        let policy = RetryPolicyConfig {
            retry_codes: vec![200, 204, 302, 408],
            pass_codes: vec![200, 301],
            max_retries: None,
        };
        assert_eq!(policy.evaluate(200), RetryCodeDecision::Default);
        assert_eq!(policy.evaluate(204), RetryCodeDecision::Default);
        assert_eq!(policy.evaluate(301), RetryCodeDecision::Default);
        assert_eq!(policy.evaluate(302), RetryCodeDecision::Default);
        assert_eq!(policy.evaluate(408), RetryCodeDecision::ForceRetry);
    }

    #[test]
    fn provider_override_merges_with_global_defaults() {
        let global_retry = vec![408, 422];
        let global_pass = vec![402];

        let inherited = RetryPolicyConfig::merged_with_global(None, &global_retry, &global_pass);
        assert_eq!(inherited.retry_codes, vec![408, 422]);
        assert_eq!(inherited.pass_codes, vec![402]);
        assert_eq!(inherited.max_retries, None);

        let provider = RetryPolicyConfig {
            retry_codes: vec![404],
            pass_codes: vec![],
            max_retries: Some(2),
        };
        let merged =
            RetryPolicyConfig::merged_with_global(Some(&provider), &global_retry, &global_pass);
        assert_eq!(merged.retry_codes, vec![404]);
        assert_eq!(merged.pass_codes, vec![402]);
        assert_eq!(merged.max_retries, Some(2));
    }

    #[test]
    fn effective_max_attempts_respects_provider_override_and_legacy_default() {
        let default_policy = RetryPolicyConfig::default();
        assert_eq!(default_policy.effective_max_attempts(3, 5), 5);
        assert_eq!(default_policy.effective_max_attempts(3, 1), 3);

        let single_attempt = RetryPolicyConfig {
            max_retries: Some(0),
            ..Default::default()
        };
        assert_eq!(single_attempt.effective_max_attempts(3, 5), 1);

        let capped = RetryPolicyConfig {
            max_retries: Some(999),
            ..Default::default()
        };
        assert_eq!(capped.effective_max_attempts(3, 5), 32);
    }
}
