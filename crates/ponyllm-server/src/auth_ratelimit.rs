//! F2 (VULN-01): client-IP-scoped authentication failure rate limiting.
//!
//! Sliding-window budget per `(resolved client IP, key-prefix)` or hashed
//! `(resolved client IP, username)` pair. The budget is consumed ONLY by
//! failed authentications; successful calls never touch it. Exceeding the
//! budget locks the pair with tiered backoff (base → ×4 → ×16), answered as
//! HTTP 429 (`auth::rate_limited`).

use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Budget {
    failures: VecDeque<Instant>,
    locked_until: Option<Instant>,
    lockout_count: u32,
}

impl Budget {
    fn fresh() -> Self {
        Self {
            failures: VecDeque::new(),
            locked_until: None,
            lockout_count: 0,
        }
    }
}

/// Anti-DoS bound on simultaneous budgets per map.
const MAX_BUDGETS: usize = 4096;

#[derive(Debug)]
struct Inner {
    budgets: HashMap<(IpAddr, &'static str), Budget>,
    /// Fixed 32-byte SHA-256 digest keys prevent unbounded memory growth from
    /// oversized unauthenticated username payloads.
    keyed_budgets: HashMap<(IpAddr, [u8; 32]), Budget>,
    last_sweep: Instant,
}

#[derive(Debug)]
pub struct AuthRateLimiter {
    window: Duration,
    limit: u32,
    lockout: Duration,
    inner: Mutex<Inner>,
}

fn hash_key(key: &str) -> [u8; 32] {
    let normalized = key.trim().to_ascii_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn evict_one_unlocked<K: Eq + std::hash::Hash + Clone>(map: &mut HashMap<K, Budget>, now: Instant) {
    // Prefer evicting an unlocked entry with the fewest failures so spraying
    // distinct keys cannot evict an active lockout on a targeted account.
    let victim = map
        .iter()
        .filter(|(_, b)| b.locked_until.is_none_or(|u| now >= u))
        .min_by_key(|(_, b)| b.failures.len())
        .map(|(k, _)| k.clone());
    if let Some(k) = victim {
        map.remove(&k);
    }
}

impl AuthRateLimiter {
    pub fn new(window_secs: u64, limit: u32, lockout_secs: u64) -> Self {
        Self {
            window: Duration::from_secs(window_secs.max(1)),
            limit: limit.max(1),
            lockout: Duration::from_secs(lockout_secs.max(1)),
            inner: Mutex::new(Inner {
                budgets: HashMap::new(),
                keyed_budgets: HashMap::new(),
                last_sweep: Instant::now(),
            }),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn prune_budget(b: &mut Budget, window: &Duration, now: Instant) {
        if b.locked_until.is_some_and(|u| now >= u) {
            b.locked_until = None;
        }
        let cutoff = now - *window;
        b.failures.retain(|t| *t >= cutoff);
    }

    fn is_blocked(&self, b: &mut Budget, now: Instant) -> bool {
        Self::prune_budget(b, &self.window, now);
        b.locked_until.is_some_and(|u| now < u) || b.failures.len() as u32 >= self.limit
    }

    fn record_in_budget(&self, b: &mut Budget, now: Instant) {
        Self::prune_budget(b, &self.window, now);
        b.failures.push_back(now);
        if b.failures.len() as u32 >= self.limit {
            let tier = b.lockout_count.min(2);
            let d = self.lockout.saturating_mul(4u32.pow(tier));
            b.locked_until = Some(now + d);
            b.lockout_count += 1;
            b.failures.clear();
        }
    }

    fn sweep(inner: &mut Inner, window: &Duration, now: Instant) {
        let cutoff = now - *window;
        let retain_live = |b: &mut Budget| {
            let locked = b.locked_until.is_some_and(|u| now < u);
            if !locked && b.locked_until.is_some() {
                b.locked_until = None;
            }
            b.failures.retain(|t| *t >= cutoff);
            !b.failures.is_empty() || locked
        };
        inner.budgets.retain(|_, b| retain_live(b));
        inner.keyed_budgets.retain(|_, b| retain_live(b));
        inner.last_sweep = now;
    }

    fn maybe_sweep(inner: &mut Inner, window: &Duration, now: Instant) {
        let due = now.duration_since(inner.last_sweep) >= *window;
        if due || inner.budgets.len() >= MAX_BUDGETS || inner.keyed_budgets.len() >= MAX_BUDGETS {
            Self::sweep(inner, window, now);
        }
    }

    pub fn check(&self, ip: IpAddr, prefix: &'static str) -> Result<(), ()> {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        Self::maybe_sweep(&mut inner, &self.window, now);
        if let Some(b) = inner.budgets.get_mut(&(ip, prefix)) {
            if self.is_blocked(b, now) {
                return Err(());
            }
        }
        Ok(())
    }

    pub fn record_failure(&self, ip: IpAddr, prefix: &'static str) {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        Self::maybe_sweep(&mut inner, &self.window, now);
        let key = (ip, prefix);
        if !inner.budgets.contains_key(&key) && inner.budgets.len() >= MAX_BUDGETS {
            evict_one_unlocked(&mut inner.budgets, now);
        }
        let b = inner.budgets.entry(key).or_insert_with(Budget::fresh);
        self.record_in_budget(b, now);
    }

    pub fn clear_failures(&self, ip: IpAddr, prefix: &'static str) {
        let mut inner = self.lock_inner();
        inner.budgets.remove(&(ip, prefix));
    }

    /// Dual-dimension `(ip, sha256(username))` pre-authentication gate.
    pub fn check_key(&self, ip: IpAddr, key: &str) -> Result<(), ()> {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        Self::maybe_sweep(&mut inner, &self.window, now);
        let k = (ip, hash_key(key));
        if let Some(b) = inner.keyed_budgets.get_mut(&k) {
            if self.is_blocked(b, now) {
                return Err(());
            }
        }
        Ok(())
    }

    /// Record a failed attempt against `(ip, sha256(username))`.
    pub fn record_failure_key(&self, ip: IpAddr, key: &str) {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        Self::maybe_sweep(&mut inner, &self.window, now);
        let k = (ip, hash_key(key));
        if !inner.keyed_budgets.contains_key(&k) && inner.keyed_budgets.len() >= MAX_BUDGETS {
            evict_one_unlocked(&mut inner.keyed_budgets, now);
        }
        let b = inner.keyed_budgets.entry(k).or_insert_with(Budget::fresh);
        self.record_in_budget(b, now);
    }

    /// Clear `(ip, sha256(username))` after successful authentication.
    pub fn clear_failures_key(&self, ip: IpAddr, key: &str) {
        let mut inner = self.lock_inner();
        inner.keyed_budgets.remove(&(ip, hash_key(key)));
    }

    pub fn prune_expired(&self) {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        Self::sweep(&mut inner, &self.window, now);
    }

    pub fn live_budget_count(&self) -> usize {
        let inner = self.lock_inner();
        inner.budgets.len() + inner.keyed_budgets.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(o: [u8; 4]) -> IpAddr {
        IpAddr::V4(o.into())
    }

    #[test]
    fn budget_allows_until_limit_then_429() {
        let rl = AuthRateLimiter::new(60, 3, 900);
        let ip = v4([203, 0, 113, 50]);
        assert_eq!(rl.check(ip, "admin"), Ok(()));
        rl.record_failure(ip, "admin");
        rl.record_failure(ip, "admin");
        assert_eq!(rl.check(ip, "admin"), Ok(()));
        rl.record_failure(ip, "admin");
        assert_eq!(rl.check(ip, "admin"), Err(()));
    }

    #[test]
    fn per_prefix_budgets_are_independent() {
        let rl = AuthRateLimiter::new(60, 3, 900);
        let ip = v4([203, 0, 113, 60]);
        for _ in 0..4 {
            rl.record_failure(ip, "admin");
        }
        assert_eq!(rl.check(ip, "admin"), Err(()));
        assert_eq!(rl.check(ip, "infer"), Ok(()));
    }

    #[test]
    fn correct_key_not_affected_without_failures() {
        let rl = AuthRateLimiter::new(60, 3, 900);
        let ip = v4([198, 51, 100, 77]);
        assert_eq!(rl.check(ip, "legacy"), Ok(()));
    }
}
