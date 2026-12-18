//! Quota-window reset & consumption-rate aware routing (P1-4).
//!
//! Implements two quota-aware gateway routing strategies inspired by `magpie`:
//! - [`GatewayRoutingStrategy::Smart`]: prioritizes active pools with usable
//!   quota whose window resets soonest ("drain before expiry"), avoiding wasted
//!   expiring quota while applying a soft reserve penalty when remaining quota
//!   drops below 15%.
//! - [`GatewayRoutingStrategy::Pace`]: balances remaining quota fraction against
//!   remaining window time (`headroom = remaining_fraction - time_remaining_ratio`),
//!   steering traffic toward under-burning pools and away from over-burning pools
//!   that would otherwise exhaust their quota window early.
//!
//! Both strategies degrade gracefully when upstream quota probes are unavailable
//! (standard metered/BYOK API keys) by ranking active pools by lower 5-hour token
//! load per active key with latency as a tie-breaker.

use crate::pool::entry::KeyState;
use crate::pool::KeyPool;
use chrono::Utc;

/// Default 5-hour rolling quota window in seconds (matching Claude/Codex/Antigravity).
pub const DEFAULT_QUOTA_WINDOW_SECS: u64 = 5 * 3600;
/// Maximum age (in ms) for an upstream remaining-fraction probe to be considered fresh.
const PROBE_FRESHNESS_MS: u64 = 6 * 3600 * 1000;
/// Soft reserve threshold below which `Smart` starts penalizing near-empty pools.
const SMART_LOW_RESERVE_FRACTION: f64 = 0.15;
/// Penalty assigned to pools with zero active keys so healthy pools always rank first.
const INACTIVE_POOL_PENALTY: f64 = 1e9;

/// Aggregated quota and consumption-rate signal for one candidate provider pool.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolQuotaSignal {
    /// Number of currently active (non-cooling, non-disabled) keys in the pool.
    pub active_keys: usize,
    /// Best (highest) fresh remaining quota fraction (`0.0..=1.0`) observed across
    /// active keys in this pool, if any upstream quota probe exists.
    pub best_remaining_fraction: Option<f64>,
    /// Seconds until the soonest known quota window reset for this pool, if known.
    pub min_reset_secs: Option<u64>,
    /// Quota window length in seconds (defaults to 5h = 18,000s).
    pub window_duration_secs: u64,
    /// Total tokens consumed in the local 5h window across active keys.
    pub tokens_used_5h: u64,
    /// Estimated end-to-end latency in milliseconds (tie-breaker).
    pub est_latency_ms: f64,
}

impl PoolQuotaSignal {
    fn safe_latency_tiebreak(&self) -> f64 {
        let lat = if self.est_latency_ms.is_finite() && self.est_latency_ms >= 0.0 {
            self.est_latency_ms
        } else {
            5000.0
        };
        (lat / 100_000.0).min(0.09)
    }

    fn safe_window_secs(&self) -> f64 {
        (self.window_duration_secs.max(60)) as f64
    }
}

/// Extract a [`PoolQuotaSignal`] from a live [`KeyPool`].
pub fn summarize_pool_quota(
    pool: &KeyPool,
    now_ms: u64,
    est_latency_ms: f64,
) -> PoolQuotaSignal {
    let keys = pool.snapshot_keys();
    let now_utc = Utc::now();
    let mut active_keys = 0usize;
    let mut best_remaining: Option<f64> = None;
    let mut min_reset_secs: Option<u64> = None;
    let mut tokens_used_5h: u64 = 0;

    for key in &keys {
        if key.current_state() != KeyState::Active {
            continue;
        }
        active_keys += 1;
        let (h5, _, _) = key.usage_tracker.query_windows(now_ms);
        tokens_used_5h = tokens_used_5h.saturating_add(h5.total_tokens);

        let (h5_probe, weekly_probe) = key.usage_tracker.last_probe_remaining();
        let fresh_frac = |p: Option<(u64, f64)>| -> Option<f64> {
            let (ts_ms, frac) = p?;
            if now_ms.saturating_sub(ts_ms) <= PROBE_FRESHNESS_MS && frac.is_finite() {
                Some(frac.clamp(0.0, 1.0))
            } else {
                None
            }
        };
        if let Some(clamped) = fresh_frac(h5_probe).or_else(|| fresh_frac(weekly_probe)) {
            best_remaining = Some(match best_remaining {
                Some(prev) => prev.max(clamped),
                None => clamped,
            });
        }

        // Check if any family quota group has an upcoming reset timestamp.
        for reset_at in key.quota_group_exhaustions().values() {
            let delta = (*reset_at - now_utc).num_seconds();
            if delta > 0 {
                let secs = delta as u64;
                min_reset_secs = Some(match min_reset_secs {
                    Some(prev) => prev.min(secs),
                    None => secs,
                });
            }
        }
    }

    PoolQuotaSignal {
        active_keys,
        best_remaining_fraction: best_remaining,
        min_reset_secs,
        window_duration_secs: DEFAULT_QUOTA_WINDOW_SECS,
        tokens_used_5h,
        est_latency_ms,
    }
}

/// Score a candidate pool for [`crate::pool::GatewayRoutingStrategy::Smart`]
/// (lower score wins).
///
/// - Pools with no active keys sort last (`INACTIVE_POOL_PENALTY`).
/// - Pools with usable quota (`remaining > 0.05`) and a known soonest reset
///   prefer the soonest reset (`reset_ratio` in `0..=1`) so expiring quota is
///   consumed before reset.
/// - Pools with `< 15%` remaining quota incur a soft reserve penalty so we do
///   not hammer an almost-empty account when a healthier one is available.
/// - Without upstream probes, falls back to lower 5h token load per active key.
pub fn score_smart(sig: &PoolQuotaSignal) -> f64 {
    if sig.active_keys == 0 {
        return INACTIVE_POOL_PENALTY + sig.safe_latency_tiebreak();
    }
    let tie = sig.safe_latency_tiebreak();
    if let Some(rem) = sig.best_remaining_fraction.filter(|r| r.is_finite()) {
        let rem = rem.clamp(0.0, 1.0);
        if rem <= 0.01 {
            // Effectively empty: push behind pools with usable quota.
            return 100.0 + tie;
        }
        let low_reserve_penalty = if rem < SMART_LOW_RESERVE_FRACTION {
            (SMART_LOW_RESERVE_FRACTION - rem) * 20.0
        } else {
            0.0
        };
        let reset_component = match sig.min_reset_secs {
            Some(secs) => (secs as f64 / sig.safe_window_secs()).clamp(0.0, 1.0),
            // Unknown reset: prefer higher remaining fraction (smaller 1 - rem).
            None => 1.0 - rem,
        };
        return reset_component + low_reserve_penalty + tie;
    }

    // Fallback when no upstream quota probe exists: prefer lower 5h load per active key.
    let load_per_key = (sig.tokens_used_5h as f64) / (sig.active_keys as f64);
    10.0 + (load_per_key / 1_000_000.0).min(50.0) + tie
}

/// Score a candidate pool for [`crate::pool::GatewayRoutingStrategy::Pace`]
/// (lower score wins).
///
/// - Computes `headroom = remaining_fraction - time_remaining_ratio`:
///   - Positive headroom (under-burning) yields a lower (better) score.
///   - Negative headroom (over-burning) yields a higher (worse) score.
/// - When `min_reset_secs` is unknown, assumes midpoint (`time_remaining_ratio = 0.5`)
///   so higher remaining quota still wins smoothly.
/// - Without upstream probes, falls back to lower 5h token load per active key.
pub fn score_pace(sig: &PoolQuotaSignal) -> f64 {
    if sig.active_keys == 0 {
        return INACTIVE_POOL_PENALTY + sig.safe_latency_tiebreak();
    }
    let tie = sig.safe_latency_tiebreak();
    if let Some(rem) = sig.best_remaining_fraction.filter(|r| r.is_finite()) {
        let rem = rem.clamp(0.0, 1.0);
        if rem <= 0.01 {
            return 100.0 + tie;
        }
        let time_remaining_ratio = match sig.min_reset_secs {
            Some(secs) => (secs as f64 / sig.safe_window_secs()).clamp(0.0, 1.0),
            None => 0.5,
        };
        // headroom in [-1.0, 1.0]; shift into [0.0, 2.0] where smaller = more headroom.
        let headroom = rem - time_remaining_ratio;
        return (1.0 - headroom) + tie;
    }

    let load_per_key = (sig.tokens_used_5h as f64) / (sig.active_keys as f64);
    10.0 + (load_per_key / 1_000_000.0).min(50.0) + tie
}


/// Convert standardized plugin [`ponyllm_plugin_sdk::QuotaSnapshot`] entries
/// into a [`PoolQuotaSignal`] so any subscription plugin automatically participates
/// in [`score_smart`] and [`score_pace`] quota-aware routing.
pub fn summarize_plugin_quota(
    snapshots: &[ponyllm_plugin_sdk::QuotaSnapshot],
    now_utc: chrono::DateTime<Utc>,
    est_latency_ms: f64,
) -> PoolQuotaSignal {
    const MAX_FUTURE_SKEW_MS: i64 = 60_000;
    let mut active_keys = 0usize;
    let mut best_remaining: Option<f64> = None;
    let mut min_reset_secs: Option<u64> = None;
    let mut window_duration_secs: u64 = DEFAULT_QUOTA_WINDOW_SECS;

    for snap in snapshots {
        if !snap.eligible {
            continue;
        }
        let mut account_min_rem: Option<f64> = None;
        let mut account_exhausted = false;
        let mut acct_min_reset: Option<(u64, u64)> = None;

        for w in &snap.windows {
            let signed_age_ms = now_utc.signed_duration_since(w.captured_at).num_milliseconds();
            if signed_age_ms < -MAX_FUTURE_SKEW_MS || signed_age_ms > PROBE_FRESHNESS_MS as i64 {
                continue;
            }
            if w.exhausted || (w.remaining_fraction.is_finite() && w.remaining_fraction <= 0.0) {
                account_exhausted = true;
            }
            if w.remaining_fraction.is_finite() {
                let clamped = w.remaining_fraction.clamp(0.0, 1.0);
                account_min_rem = Some(match account_min_rem {
                    Some(prev) => prev.min(clamped),
                    None => clamped,
                });
            }
            if let Some(resets_at) = w.resets_at {
                let secs = resets_at.signed_duration_since(now_utc).num_seconds();
                if secs > 0 {
                    let secs_u64 = secs as u64;
                    let dur = w
                        .window_duration_secs
                        .map(|d| d.max(60))
                        .unwrap_or(DEFAULT_QUOTA_WINDOW_SECS);
                    let replace = match acct_min_reset {
                        Some((prev_secs, _)) => secs_u64 < prev_secs,
                        None => true,
                    };
                    if replace {
                        acct_min_reset = Some((secs_u64, dur));
                    }
                }
            }
        }
        if !account_exhausted {
            active_keys += 1;
            if let Some(rem) = account_min_rem {
                best_remaining = Some(match best_remaining {
                    Some(prev) => prev.max(rem),
                    None => rem,
                });
            }
            if let Some((secs_u64, dur)) = acct_min_reset {
                let replace = match min_reset_secs {
                    Some(prev) => secs_u64 < prev,
                    None => true,
                };
                if replace {
                    min_reset_secs = Some(secs_u64);
                    window_duration_secs = dur;
                }
            }
        }
    }

    PoolQuotaSignal {
        active_keys,
        best_remaining_fraction: best_remaining,
        min_reset_secs,
        window_duration_secs,
        tokens_used_5h: 0,
        est_latency_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(active: usize, rem: Option<f64>, reset: Option<u64>, tokens_5h: u64) -> PoolQuotaSignal {
        PoolQuotaSignal {
            active_keys: active,
            best_remaining_fraction: rem,
            min_reset_secs: reset,
            window_duration_secs: DEFAULT_QUOTA_WINDOW_SECS,
            tokens_used_5h: tokens_5h,
            est_latency_ms: 500.0,
        }
    }

    #[test]
    fn smart_prefers_soonest_reset_when_quota_is_healthy() {
        let resets_in_30m = sig(1, Some(0.60), Some(1800), 0);
        let resets_in_4h = sig(1, Some(0.80), Some(14400), 0);
        assert!(
            score_smart(&resets_in_30m) < score_smart(&resets_in_4h),
            "Smart must drain soonest-resetting healthy quota first"
        );
    }

    #[test]
    fn smart_penalizes_nearly_empty_pool_and_inactive_pool() {
        let almost_empty = sig(1, Some(0.02), Some(600), 0);
        let healthy = sig(1, Some(0.50), Some(7200), 0);
        let inactive = sig(0, Some(0.90), Some(600), 0);
        assert!(score_smart(&healthy) < score_smart(&almost_empty));
        assert!(score_smart(&almost_empty) < score_smart(&inactive));
    }

    #[test]
    fn pace_prefers_under_burning_over_over_burning_pool() {
        // Pool A: 80% remaining with 50% of window left -> headroom +0.30 (under-burning)
        let under_burning = sig(1, Some(0.80), Some(9000), 0);
        // Pool B: 30% remaining with 80% of window left -> headroom -0.50 (over-burning)
        let over_burning = sig(1, Some(0.30), Some(14400), 0);
        assert!(
            score_pace(&under_burning) < score_pace(&over_burning),
            "Pace must prefer under-burning pool over over-burning pool"
        );
    }

    #[test]
    fn fallback_without_probes_balances_by_5h_token_load_per_key() {
        let light = sig(2, None, None, 200_000); // 100k/key
        let heavy = sig(1, None, None, 500_000); // 500k/key
        assert!(score_smart(&light) < score_smart(&heavy));
        assert!(score_pace(&light) < score_pace(&heavy));
    }

    #[test]
    fn non_finite_remaining_fraction_never_produces_nan_or_beats_healthy_pool() {
        let nan_pool = sig(1, Some(f64::NAN), Some(600), 500_000);
        let healthy = sig(1, Some(0.80), Some(3600), 0);
        assert!(score_smart(&nan_pool).is_finite());
        assert!(score_pace(&nan_pool).is_finite());
        assert!(score_smart(&healthy) < score_smart(&nan_pool));
        assert!(score_pace(&healthy) < score_pace(&nan_pool));
    }
}
