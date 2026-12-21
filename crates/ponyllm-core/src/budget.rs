//! Concurrent reservation (Reserve/Release), sliding-window token/USD budgets,
//! model-subset local exclusion, and upstream key/provider spend caps.
//!
//! Inspired by `magpie`'s `gwbudget` + `key_spend` + `budget` subsystems:
//! - Requests atomically **reserve** estimated tokens / micro-USD before hitting
//!   any upstream, preventing concurrent burst overshoot past tight caps.
//! - [`BudgetReservation`] is an RAII guard: calling [`BudgetReservation::settle`]
//!   replaces the reservation with actual usage, while dropping without settling
//!   (upstream error, client disconnect, panic) automatically releases the hold.
//! - Monetary amounts are stored internally as integer micro-USD (`1 USD = 1_000_000`)
//!   so `BudgetRule` and `SpendCapConfig` derive `PartialEq, Eq, Hash` cleanly
//!   without IEEE-754 rounding drift on reserve/release.
//! - Rules scoped to a model subset (`models: Some(vec![...])`) support partial
//!   exhaustion: [`BudgetTracker::spent_model_patterns`] reports only the exhausted
//!   subsets so other models on the same key remain routable.

use crate::user::model_matches_allowlist;
use chrono::{DateTime, Datelike, TimeZone, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Fixed-point scale: 1 USD = 1,000,000 micro-USD.
pub const MICRO_USD_PER_USD: f64 = 1_000_000.0;

/// Maximum configurable USD cap ($1,000,000), matching magpie's `MaxSpendCap`.
pub const MAX_SPEND_CAP_USD: f64 = 1_000_000.0;

/// Maximum configurable micro-USD cap.
pub const MAX_SPEND_CAP_MICRO_USD: u64 = 1_000_000 * 1_000_000;

/// Current UNIX timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Convert a non-negative finite USD amount into micro-USD (rounding up so
/// small non-zero costs are never silently truncated to zero on reservation).
pub fn usd_to_micro_usd_ceil(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    let scaled = (usd * MICRO_USD_PER_USD).ceil();
    if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    }
}

/// Convert micro-USD back to USD float for display/serialization.
pub fn micro_usd_to_usd(micro: u64) -> f64 {
    micro as f64 / MICRO_USD_PER_USD
}

/// Time window period for a budget rule or upstream spend cap.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum BudgetPeriod {
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Total,
}

impl BudgetPeriod {
    pub fn as_str(&self) -> &'static str {
        match self {
            BudgetPeriod::Hourly => "hourly",
            BudgetPeriod::Daily => "daily",
            BudgetPeriod::Weekly => "weekly",
            BudgetPeriod::Monthly => "monthly",
            BudgetPeriod::Total => "total",
        }
    }

    /// Compute the deterministic window identifier and optional UNIX reset
    /// timestamp (seconds) for `now_secs` in UTC.
    ///
    /// - `Hourly`: UTC clock hour `[HH:00:00, HH+1:00:00)`
    /// - `Daily`: UTC calendar day `[00:00:00, next 00:00:00)`
    /// - `Weekly`: ISO Monday-to-Monday UTC week (1970-01-01 was Thursday, so
    ///   offset by +3 days aligns bucket 0 to Monday 1969-12-29 00:00:00 UTC)
    /// - `Monthly`: UTC calendar month `[YYYY-MM-01 00:00:00, next 1st)`
    /// - `Total`: monotonic bucket `0`, never resets (`None`)
    pub fn window_key_and_reset(&self, now_secs: u64) -> (u64, Option<u64>) {
        match self {
            BudgetPeriod::Hourly => {
                let bucket = now_secs / 3600;
                (bucket, Some(bucket.saturating_add(1).saturating_mul(3600)))
            }
            BudgetPeriod::Daily => {
                let bucket = now_secs / 86_400;
                (bucket, Some(bucket.saturating_add(1).saturating_mul(86_400)))
            }
            BudgetPeriod::Weekly => {
                const WEEK_SECS: u64 = 7 * 86_400;
                const THU_TO_MON_OFFSET: u64 = 3 * 86_400;
                let shifted = now_secs.saturating_add(THU_TO_MON_OFFSET);
                let bucket = shifted / WEEK_SECS;
                let next_shifted = bucket.saturating_add(1).saturating_mul(WEEK_SECS);
                let reset = next_shifted.saturating_sub(THU_TO_MON_OFFSET);
                (bucket, Some(reset))
            }
            BudgetPeriod::Monthly => {
                let dt: DateTime<Utc> = Utc
                    .timestamp_opt(now_secs as i64, 0)
                    .single()
                    .unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap());
                let year = dt.year();
                let month = dt.month(); // 1..=12
                let bucket = (year as u64).saturating_mul(12).saturating_add((month - 1) as u64);
                let (next_year, next_month) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                let reset = Utc
                    .with_ymd_and_hms(next_year, next_month, 1, 0, 0, 0)
                    .single()
                    .map(|d| d.timestamp().max(0) as u64);
                (bucket, reset)
            }
            BudgetPeriod::Total => (0, None),
        }
    }
}

mod serde_opt_usd_micro {
    use super::*;

    pub fn serialize<S: Serializer>(val: &Option<u64>, s: S) -> Result<S::Ok, S::Error> {
        match val {
            Some(micro) => s.serialize_some(&micro_usd_to_usd(*micro)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        let opt = Option::<f64>::deserialize(d)?;
        match opt {
            None => Ok(None),
            Some(v) => {
                if !v.is_finite() || v <= 0.0 || v > MAX_SPEND_CAP_USD {
                    return Err(serde::de::Error::custom(format!(
                        "max_usd must be finite and in (0, {MAX_SPEND_CAP_USD}], got {v}"
                    )));
                }
                Ok(Some(usd_to_micro_usd_ceil(v)))
            }
        }
    }
}

mod serde_usd_micro {
    use super::*;

    pub fn serialize<S: Serializer>(val: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(micro_usd_to_usd(*val))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let v = f64::deserialize(d)?;
        if !v.is_finite() || v <= 0.0 || v > MAX_SPEND_CAP_USD {
            return Err(serde::de::Error::custom(format!(
                "max_usd must be finite and in (0, {MAX_SPEND_CAP_USD}], got {v}"
            )));
        }
        Ok(usd_to_micro_usd_ceil(v))
    }
}

/// Sliding-window budget rule for a gateway key or managed user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct BudgetRule {
    /// Period window (`hourly` | `daily` | `weekly` | `monthly` | `total`).
    pub period: BudgetPeriod,
    /// Optional token ceiling for this window (prompt + completion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Optional monetary ceiling in USD for this window (stored as micro-USD).
    #[serde(
        default,
        rename = "max_usd",
        skip_serializing_if = "Option::is_none",
        with = "serde_opt_usd_micro"
    )]
    pub max_micro_usd: Option<u64>,
    /// Optional model allowlist/subset patterns this rule governs.
    /// `None` or empty = applies to all models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

impl BudgetRule {
    /// Whether this rule applies to `model`.
    pub fn matches_model(&self, model: &str) -> bool {
        match &self.models {
            None => true,
            Some(list) if list.is_empty() => true,
            Some(list) => list.iter().any(|pat| model_matches_allowlist(pat, model)),
        }
    }

    /// Stable slot key derived from `(period, sorted model patterns)` so
    /// adding or reordering unrelated rules preserves in-flight counters.
    pub fn slot_key(&self) -> String {
        let mut pats = self.models.clone().unwrap_or_default();
        pats.sort();
        pats.dedup();
        if pats.is_empty() {
            format!("{}|*", self.period.as_str())
        } else {
            format!("{}|{}", self.period.as_str(), pats.join(","))
        }
    }
}

/// Monetary spend cap for an upstream provider or upstream API key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SpendCapConfig {
    /// Period window (`hourly` | `daily` | `weekly` | `monthly` | `total`).
    pub period: BudgetPeriod,
    /// Spend cap in USD (stored internally as micro-USD).
    #[serde(rename = "max_usd", with = "serde_usd_micro")]
    pub max_micro_usd: u64,
}

impl SpendCapConfig {
    pub fn new_usd(period: BudgetPeriod, max_usd: f64) -> Self {
        Self {
            period,
            max_micro_usd: usd_to_micro_usd_ceil(max_usd).min(MAX_SPEND_CAP_MICRO_USD),
        }
    }

    pub fn slot_key(&self) -> String {
        format!("spend|{}", self.period.as_str())
    }
}

/// Refusal returned when a budget reservation cannot be satisfied.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("budget exhausted for '{entity_id}' ({period:?}): {reason}")]
pub struct BudgetRefusal {
    pub entity_id: String,
    pub period: BudgetPeriod,
    pub retry_after_secs: Option<u64>,
    pub reset_at: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Default)]
struct WindowSlot {
    window_id: u64,
    settled_tokens: u64,
    reserved_tokens: u64,
    settled_micro_usd: u64,
    reserved_micro_usd: u64,
}

impl WindowSlot {
    fn roll_if_needed(&mut self, current_window: u64) {
        if current_window > self.window_id {
            self.window_id = current_window;
            self.settled_tokens = 0;
            self.reserved_tokens = 0;
            self.settled_micro_usd = 0;
            self.reserved_micro_usd = 0;
        }
    }

    fn total_tokens(&self) -> u64 {
        self.settled_tokens.saturating_add(self.reserved_tokens)
    }

    fn total_micro_usd(&self) -> u64 {
        self.settled_micro_usd.saturating_add(self.reserved_micro_usd)
    }
}

#[derive(Debug, Default)]
struct EntityBudgetState {
    slots: HashMap<String, WindowSlot>,
}

#[derive(Debug, Clone)]
struct ReservedSlot {
    slot_key: String,
    period: BudgetPeriod,
    window_id: u64,
    tokens: u64,
    micro_usd: u64,
}

/// RAII reservation handle returned by [`BudgetTracker::reserve`].
///
/// Call [`BudgetReservation::settle`] when the request finishes to swap the
/// estimated reservation for actual usage. Dropping without calling `settle`
/// releases the reserved tokens and micro-USD automatically.
#[derive(Debug)]
pub struct BudgetReservation {
    entities: Arc<DashMap<String, Mutex<EntityBudgetState>>>,
    entity_id: String,
    slots: Vec<ReservedSlot>,
    settled: bool,
}

impl BudgetReservation {
    /// Release the reserved estimate and commit actual usage atomically.
    pub fn settle(self, actual_tokens: u64, actual_usd: f64) {
        self.settle_at(actual_tokens, actual_usd, now_unix_secs());
    }

    /// Deterministic timestamp variant of [`Self::settle`] for tests.
    pub fn settle_at(mut self, actual_tokens: u64, actual_usd: f64, now_secs: u64) {
        if self.settled {
            return;
        }
        self.settled = true;
        let actual_micro = usd_to_micro_usd_ceil(actual_usd);
        if let Some(entry) = self.entities.get(&self.entity_id) {
            let mut state = entry.lock();
            for r in &self.slots {
                let (cur_win, _) = r.period.window_key_and_reset(now_secs);
                let slot = state.slots.entry(r.slot_key.clone()).or_default();
                if slot.window_id == r.window_id {
                    slot.reserved_tokens = slot.reserved_tokens.saturating_sub(r.tokens);
                    slot.reserved_micro_usd = slot.reserved_micro_usd.saturating_sub(r.micro_usd);
                }
                slot.roll_if_needed(cur_win);
                slot.settled_tokens = slot.settled_tokens.saturating_add(actual_tokens);
                slot.settled_micro_usd = slot.settled_micro_usd.saturating_add(actual_micro);
            }
        }
    }

    /// Release the reservation without recording any settled usage.
    pub fn cancel(mut self) {
        self.release_inner();
        self.settled = true;
    }

    fn release_inner(&self) {
        if self.slots.is_empty() {
            return;
        }
        if let Some(entry) = self.entities.get(&self.entity_id) {
            let mut state = entry.lock();
            for r in &self.slots {
                if let Some(slot) = state.slots.get_mut(&r.slot_key) {
                    if slot.window_id == r.window_id {
                        slot.reserved_tokens = slot.reserved_tokens.saturating_sub(r.tokens);
                        slot.reserved_micro_usd =
                            slot.reserved_micro_usd.saturating_sub(r.micro_usd);
                    }
                }
            }
        }
    }
}

impl Drop for BudgetReservation {
    fn drop(&mut self) {
        if !self.settled {
            self.release_inner();
            self.settled = true;
        }
    }
}

/// Unified concurrent reservation, sliding-window budget, and upstream spend-cap tracker.
#[derive(Debug, Clone, Default)]
pub struct BudgetTracker {
    entities: Arc<DashMap<String, Mutex<EntityBudgetState>>>,
}

impl BudgetTracker {
    pub fn new() -> Self {
        Self {
            entities: Arc::new(DashMap::new()),
        }
    }

    /// Atomically check and reserve `est_tokens` / `est_usd` across every rule in
    /// `rules` that matches `model`. All-or-nothing: if any rule would be exceeded,
    /// nothing is reserved and a [`BudgetRefusal`] with `retry_after_secs` is returned.
    pub fn reserve(
        &self,
        entity_id: &str,
        rules: &[BudgetRule],
        model: &str,
        est_tokens: u64,
        est_usd: f64,
        now_secs: u64,
    ) -> Result<BudgetReservation, BudgetRefusal> {
        let matching: Vec<&BudgetRule> = rules.iter().filter(|r| r.matches_model(model)).collect();
        if matching.is_empty() {
            return Ok(BudgetReservation {
                entities: self.entities.clone(),
                entity_id: entity_id.to_string(),
                slots: Vec::new(),
                settled: true,
            });
        }

        let est_micro = usd_to_micro_usd_ceil(est_usd);
        let entry = self
            .entities
            .entry(entity_id.to_string())
            .or_insert_with(|| Mutex::new(EntityBudgetState::default()));
        let mut state = entry.lock();

        // Phase 1: Roll expired windows and validate all matching rules before mutating.
        let mut planned: Vec<ReservedSlot> = Vec::with_capacity(matching.len());
        for rule in &matching {
            let slot_key = rule.slot_key();
            let (cur_win, reset_at) = rule.period.window_key_and_reset(now_secs);
            let slot = state.slots.entry(slot_key.clone()).or_default();
            slot.roll_if_needed(cur_win);

            let retry_after = reset_at.map(|r| r.saturating_sub(now_secs).max(1));

            if let Some(max_tok) = rule.max_tokens {
                let current = slot.total_tokens();
                if max_tok == 0 || current >= max_tok || current.saturating_add(est_tokens) > max_tok
                {
                    return Err(BudgetRefusal {
                        entity_id: entity_id.to_string(),
                        period: rule.period,
                        retry_after_secs: retry_after,
                        reset_at,
                        reason: format!(
                            "token limit reached: current {} + est {} > limit {}",
                            current, est_tokens, max_tok
                        ),
                    });
                }
            }

            if let Some(max_micro) = rule.max_micro_usd {
                let current = slot.total_micro_usd();
                if max_micro == 0
                    || current >= max_micro
                    || current.saturating_add(est_micro) > max_micro
                {
                    return Err(BudgetRefusal {
                        entity_id: entity_id.to_string(),
                        period: rule.period,
                        retry_after_secs: retry_after,
                        reset_at,
                        reason: format!(
                            "spend limit reached: current ${:.4} + est ${:.4} > limit ${:.4}",
                            micro_usd_to_usd(current),
                            micro_usd_to_usd(est_micro),
                            micro_usd_to_usd(max_micro)
                        ),
                    });
                }
            }

            if !planned.iter().any(|p| p.slot_key == slot_key) {
                planned.push(ReservedSlot {
                    slot_key,
                    period: rule.period,
                    window_id: cur_win,
                    tokens: est_tokens,
                    micro_usd: est_micro,
                });
            }
        }

        // Phase 2: All matching rules passed — commit reservations atomically.
        for r in &planned {
            let slot = state.slots.entry(r.slot_key.clone()).or_default();
            slot.reserved_tokens = slot.reserved_tokens.saturating_add(r.tokens);
            slot.reserved_micro_usd = slot.reserved_micro_usd.saturating_add(r.micro_usd);
        }

        Ok(BudgetReservation {
            entities: self.entities.clone(),
            entity_id: entity_id.to_string(),
            slots: planned,
            settled: false,
        })
    }

    /// Return model patterns from model-scoped rules (`models: Some(non_empty)`)
    /// that are currently exhausted, enabling partial candidate filtering without
    /// blocking other models on the same key.
    pub fn spent_model_patterns(
        &self,
        entity_id: &str,
        rules: &[BudgetRule],
        now_secs: u64,
    ) -> Vec<String> {
        let Some(entry) = self.entities.get(entity_id) else {
            return Vec::new();
        };
        let mut state = entry.lock();
        let mut exhausted = Vec::new();

        for rule in rules {
            let Some(models) = &rule.models else {
                continue;
            };
            if models.is_empty() {
                continue;
            }
            let slot_key = rule.slot_key();
            let (cur_win, _) = rule.period.window_key_and_reset(now_secs);
            let Some(slot) = state.slots.get_mut(&slot_key) else {
                continue;
            };
            slot.roll_if_needed(cur_win);

            let tok_exhausted = rule
                .max_tokens
                .map(|lim| lim == 0 || slot.total_tokens() >= lim)
                .unwrap_or(false);
            let usd_exhausted = rule
                .max_micro_usd
                .map(|lim| lim == 0 || slot.total_micro_usd() >= lim)
                .unwrap_or(false);

            if tok_exhausted || usd_exhausted {
                for pat in models {
                    if !exhausted.contains(pat) {
                        exhausted.push(pat.clone());
                    }
                }
            }
        }

        exhausted
    }

    /// Check whether an upstream provider or upstream key has hit any of its
    /// configured [`SpendCapConfig`] windows.
    pub fn is_spend_capped(&self, entity_id: &str, caps: &[SpendCapConfig], now_secs: u64) -> bool {
        if caps.is_empty() {
            return false;
        }
        let Some(entry) = self.entities.get(entity_id) else {
            return caps.iter().any(|c| c.max_micro_usd == 0);
        };
        let mut state = entry.lock();
        for cap in caps {
            if cap.max_micro_usd == 0 {
                return true;
            }
            let slot_key = cap.slot_key();
            let (cur_win, _) = cap.period.window_key_and_reset(now_secs);
            if let Some(slot) = state.slots.get_mut(&slot_key) {
                slot.roll_if_needed(cur_win);
                if slot.total_micro_usd() >= cap.max_micro_usd {
                    return true;
                }
            }
        }
        false
    }

    /// Record settled upstream monetary spend (USD) against every configured
    /// spend cap window for `entity_id`.
    pub fn record_spend(
        &self,
        entity_id: &str,
        caps: &[SpendCapConfig],
        cost_usd: f64,
        now_secs: u64,
    ) {
        if caps.is_empty() {
            return;
        }
        let micro = usd_to_micro_usd_ceil(cost_usd);
        if micro == 0 {
            return;
        }
        let entry = self
            .entities
            .entry(entity_id.to_string())
            .or_insert_with(|| Mutex::new(EntityBudgetState::default()));
        let mut state = entry.lock();
        for cap in caps {
            let slot_key = cap.slot_key();
            let (cur_win, _) = cap.period.window_key_and_reset(now_secs);
            let slot = state.slots.entry(slot_key).or_default();
            slot.roll_if_needed(cur_win);
            slot.settled_micro_usd = slot.settled_micro_usd.saturating_add(micro);
        }
    }

    /// Snapshot `(settled_tokens, reserved_tokens, settled_micro_usd, reserved_micro_usd)`
    /// for a given entity and rule slot key.
    pub fn snapshot_slot(
        &self,
        entity_id: &str,
        slot_key: &str,
        period: BudgetPeriod,
        now_secs: u64,
    ) -> (u64, u64, u64, u64) {
        let Some(entry) = self.entities.get(entity_id) else {
            return (0, 0, 0, 0);
        };
        let mut state = entry.lock();
        let Some(slot) = state.slots.get_mut(slot_key) else {
            return (0, 0, 0, 0);
        };
        let (cur_win, _) = period.window_key_and_reset(now_secs);
        slot.roll_if_needed(cur_win);
        (
            slot.settled_tokens,
            slot.reserved_tokens,
            slot.settled_micro_usd,
            slot.reserved_micro_usd,
        )
    }
}

/// Canonical entity key for a downstream gateway key.
pub fn gateway_key_entity(key_id: &str) -> String {
    format!("gw_key:{key_id}")
}

/// Canonical entity key for an upstream provider.
pub fn upstream_provider_entity(provider: &str) -> String {
    format!("up_provider:{provider}")
}

/// Canonical entity key for an upstream API key within a provider.
pub fn upstream_key_entity(provider: &str, key_id: &str) -> String {
    format!("up_key:{provider}:{key_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn test_window_boundaries_hourly_daily_weekly_monthly_total() {
        // 2026-12-20 19:30:00 UTC (Sunday)
        let sun = Utc.with_ymd_and_hms(2026, 12, 20, 19, 30, 0).unwrap().timestamp() as u64;
        // 2026-12-21 00:00:00 UTC (Monday — next week!)
        let mon = Utc.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap().timestamp() as u64;

        let (h1, h1_reset) = BudgetPeriod::Hourly.window_key_and_reset(sun);
        assert_eq!(h1_reset, Some(sun + 1800));
        let (h2, _) = BudgetPeriod::Hourly.window_key_and_reset(sun + 1800);
        assert_eq!(h2, h1 + 1);

        let (d1, d1_reset) = BudgetPeriod::Daily.window_key_and_reset(sun);
        assert_eq!(d1_reset, Some(mon));
        let (d2, _) = BudgetPeriod::Daily.window_key_and_reset(mon);
        assert_eq!(d2, d1 + 1);

        let (w1, w1_reset) = BudgetPeriod::Weekly.window_key_and_reset(sun);
        assert_eq!(w1_reset, Some(mon));
        let (w2, _) = BudgetPeriod::Weekly.window_key_and_reset(mon);
        assert_eq!(w2, w1 + 1);

        let (m1, m1_reset) = BudgetPeriod::Monthly.window_key_and_reset(sun);
        let jan1 = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap().timestamp() as u64;
        assert_eq!(m1_reset, Some(jan1));
        let (m2, _) = BudgetPeriod::Monthly.window_key_and_reset(jan1);
        assert_eq!(m2, m1 + 1);

        let (t1, t1_reset) = BudgetPeriod::Total.window_key_and_reset(sun);
        assert_eq!(t1, 0);
        assert_eq!(t1_reset, None);
    }

    #[test]
    fn test_concurrent_reservation_prevents_burst_overshoot() {
        let tracker = BudgetTracker::new();
        let rules = vec![BudgetRule {
            period: BudgetPeriod::Daily,
            max_tokens: Some(500),
            max_micro_usd: None,
            models: None,
        }];
        let now = 1_700_000_000;
        let accepted = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        // 20 concurrent threads each trying to reserve 100 tokens against a 500-token cap:
        // exactly 5 must succeed, 15 must be rejected!
        for _ in 0..20 {
            let t = tracker.clone();
            let r = rules.clone();
            let acc = accepted.clone();
            handles.push(thread::spawn(move || {
                if let Ok(guard) = t.reserve("gw_key:burst", &r, "gpt-4o", 100, 0.0, now) {
                    acc.fetch_add(1, Ordering::SeqCst);
                    // Hold briefly so all threads contend simultaneously
                    thread::sleep(std::time::Duration::from_millis(15));
                    guard.settle_at(100, 0.0, now);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 5);
        let (settled, reserved, _, _) =
            tracker.snapshot_slot("gw_key:burst", &rules[0].slot_key(), BudgetPeriod::Daily, now);
        assert_eq!(settled, 500);
        assert_eq!(reserved, 0);
    }

    #[test]
    fn test_raii_drop_releases_reservation_on_abort() {
        let tracker = BudgetTracker::new();
        let rules = vec![BudgetRule {
            period: BudgetPeriod::Hourly,
            max_tokens: Some(1000),
            max_micro_usd: Some(usd_to_micro_usd_ceil(1.0)),
            models: None,
        }];
        let now = 1_700_000_000;

        {
            let _guard = tracker
                .reserve("gw_key:abort", &rules, "claude-4", 800, 0.80, now)
                .unwrap();
            // Second concurrent request exceeds 1000 tokens -> rejected
            let err = tracker
                .reserve("gw_key:abort", &rules, "claude-4", 300, 0.10, now)
                .unwrap_err();
            assert!(err.retry_after_secs.unwrap() >= 1);
        } // _guard dropped without settle -> reservation released!

        let (settled, reserved, settled_u, reserved_u) =
            tracker.snapshot_slot("gw_key:abort", &rules[0].slot_key(), BudgetPeriod::Hourly, now);
        assert_eq!((settled, reserved, settled_u, reserved_u), (0, 0, 0, 0));

        // Now the request succeeds cleanly
        let guard2 = tracker
            .reserve("gw_key:abort", &rules, "claude-4", 300, 0.10, now)
            .unwrap();
        guard2.settle_at(250, 0.05, now);
        let (settled, reserved, settled_u, reserved_u) =
            tracker.snapshot_slot("gw_key:abort", &rules[0].slot_key(), BudgetPeriod::Hourly, now);
        assert_eq!(settled, 250);
        assert_eq!(reserved, 0);
        assert_eq!(settled_u, 50_000);
        assert_eq!(reserved_u, 0);
    }

    #[test]
    fn test_model_subset_local_exclusion() {
        let tracker = BudgetTracker::new();
        let rules = vec![
            BudgetRule {
                period: BudgetPeriod::Daily,
                max_tokens: Some(100),
                max_micro_usd: None,
                models: Some(vec!["openai/gpt-4o".to_string()]),
            },
            BudgetRule {
                period: BudgetPeriod::Daily,
                max_tokens: Some(10_000),
                max_micro_usd: None,
                models: Some(vec!["deepseek/*".to_string()]),
            },
        ];
        let now = 1_700_000_000;

        let g = tracker
            .reserve("gw_key:subset", &rules, "openai/gpt-4o", 100, 0.0, now)
            .unwrap();
        g.settle_at(100, 0.0, now);

        // Only openai/gpt-4o is exhausted; deepseek/* remains routable
        let spent = tracker.spent_model_patterns("gw_key:subset", &rules, now);
        assert_eq!(spent, vec!["openai/gpt-4o".to_string()]);
        assert!(tracker
            .reserve("gw_key:subset", &rules, "openai/gpt-4o", 10, 0.0, now)
            .is_err());
        assert!(tracker
            .reserve("gw_key:subset", &rules, "deepseek/deepseek-chat", 100, 0.0, now)
            .is_ok());
    }

    #[test]
    fn test_upstream_spend_cap_and_window_rollover() {
        let tracker = BudgetTracker::new();
        let caps = vec![SpendCapConfig::new_usd(BudgetPeriod::Daily, 5.0)];
        let day1 = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap().timestamp() as u64;
        let day2 = day1 + 86_400;

        assert!(!tracker.is_spend_capped("up_provider:openai", &caps, day1));
        tracker.record_spend("up_provider:openai", &caps, 3.25, day1);
        assert!(!tracker.is_spend_capped("up_provider:openai", &caps, day1));
        tracker.record_spend("up_provider:openai", &caps, 1.75, day1);
        assert!(tracker.is_spend_capped("up_provider:openai", &caps, day1));

        // Rolls over cleanly on next UTC day
        assert!(!tracker.is_spend_capped("up_provider:openai", &caps, day2));
    }

    #[test]
    fn test_serde_rejects_invalid_max_usd() {
        let bad_zero = r#"{"period":"daily","max_usd":0.0}"#;
        assert!(serde_json::from_str::<SpendCapConfig>(bad_zero).is_err());
        let bad_neg = r#"{"period":"daily","max_usd":-1.0}"#;
        assert!(serde_json::from_str::<BudgetRule>(bad_neg).is_err());
        let bad_huge = r#"{"period":"daily","max_usd":2000000.0}"#;
        assert!(serde_json::from_str::<SpendCapConfig>(bad_huge).is_err());

        let ok = r#"{"period":"weekly","max_usd":12.5,"max_tokens":50000,"models":["deepseek/*"]}"#;
        let parsed: BudgetRule = serde_json::from_str(ok).unwrap();
        assert_eq!(parsed.period, BudgetPeriod::Weekly);
        assert_eq!(parsed.max_micro_usd, Some(12_500_000));
        assert_eq!(parsed.max_tokens, Some(50_000));
    }

    #[test]
    fn test_backward_clock_skew_does_not_wipe_counters() {
        let tracker = BudgetTracker::new();
        let rules = vec![BudgetRule {
            period: BudgetPeriod::Hourly,
            max_tokens: Some(100),
            max_micro_usd: None,
            models: None,
        }];
        let t1 = 1_700_003_600;
        let res = tracker.reserve("gw_key:skew", &rules, "gpt-4o", 50, 0.0, t1).unwrap();
        res.settle_at(80, 0.0, t1);

        let t_back = t1 - 120;
        let err = tracker.reserve("gw_key:skew", &rules, "gpt-4o", 30, 0.0, t_back);
        assert!(err.is_err(), "backward clock skew must not reset active budget");
    }

    #[test]
    fn test_duplicate_slot_key_rules_do_not_double_charge() {
        let tracker = BudgetTracker::new();
        let rules = vec![
            BudgetRule {
                period: BudgetPeriod::Daily,
                max_tokens: Some(200),
                max_micro_usd: None,
                models: None,
            },
            BudgetRule {
                period: BudgetPeriod::Daily,
                max_tokens: None,
                max_micro_usd: Some(1_000_000),
                models: None,
            },
        ];
        let now = 1_700_000_000;
        let res = tracker.reserve("gw_key:dup", &rules, "gpt-4o", 50, 0.10, now).unwrap();
        res.settle_at(100, 0.25, now);

        let (settled_tok, reserved_tok, settled_usd, reserved_usd) =
            tracker.snapshot_slot("gw_key:dup", &rules[0].slot_key(), BudgetPeriod::Daily, now);
        assert_eq!(settled_tok, 100, "must settle 1x tokens, not 2x");
        assert_eq!(reserved_tok, 0);
        assert_eq!(settled_usd, 250_000, "must settle 1x USD, not 2x");
        assert_eq!(reserved_usd, 0);
    }
}
