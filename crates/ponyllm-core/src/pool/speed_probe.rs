//! Speed-strategy tie-band hysteresis and periodic cold-node probing (P0-4).
//!
//! Pure latency sorting has two failure modes:
//! 1. **Cache thrashing**: two healthy providers differing by a few milliseconds
//!    flip-flop on every request, destroying upstream prompt caches. Candidates
//!    within [`SPEED_TIE_BAND_RATIO`] (1.10x) of the fastest measured candidate
//!    are treated as tied and preserve their prior stable order.
//! 2. **Cold-node starvation**: an unmeasured candidate (or one that recovered
//!    after a slow spell) would sit behind measured nodes forever. Every
//!    [`SPEED_PROBE_EVERY`] (5th) non-affinity-pinned request promotes one
//!    unmeasured healthy probe-eligible candidate to the front in round-robin
//!    order.

use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Candidates within 10% of the fastest measured latency count as tied and
/// preserve their prior order to avoid prompt-cache thrashing.
pub const SPEED_TIE_BAND_RATIO: f64 = 1.10;

/// One in every `SPEED_PROBE_EVERY` non-affinity-pinned requests probes an
/// unmeasured healthy candidate (round-robin across unmeasured candidates).
pub const SPEED_PROBE_EVERY: u64 = 5;

/// Hard cap on distinct tracked route keys to prevent unbounded memory growth
/// under high-cardinality or adversarial model names; overflow routes share a
/// single fallback probe counter.
pub const MAX_TRACKED_ROUTES: usize = 512;

/// Snapshot of a single candidate's speed/health inputs for deterministic ordering.
#[derive(Debug, Clone, Copy)]
pub struct SpeedCandidate {
    pub est_latency_ms: f64,
    pub measured: bool,
    pub healthy: bool,
    /// Whether this candidate is eligible to win a periodic cold-node probe
    /// (e.g. shares the top priority band and is not overridden by a higher
    /// explicit priority / auto-routing tier).
    pub probe_eligible: bool,
}

#[derive(Debug, Default)]
struct RouteProbeState {
    requests: AtomicU64,
    probe_turns: AtomicU64,
}

/// Thread-safe per-route probe counter backing `GatewayRoutingStrategy::Speed`.
#[derive(Debug, Default)]
pub struct SpeedProbeTracker {
    routes: DashMap<String, RouteProbeState>,
    overflow: RouteProbeState,
}

impl SpeedProbeTracker {
    pub fn new() -> Self {
        Self {
            routes: DashMap::new(),
            overflow: RouteProbeState::default(),
        }
    }

    /// Number of currently tracked route keys (bounded by [`MAX_TRACKED_ROUTES`]).
    pub fn tracked_route_count(&self) -> usize {
        self.routes.len()
    }

    fn next_probe_turn(&self, route_key: &str) -> Option<usize> {
        // Hot path: avoid String allocation and write-shard lock when key exists.
        if let Some(entry) = self.routes.get(route_key) {
            let count = entry.requests.fetch_add(1, Ordering::Relaxed) + 1;
            if count % SPEED_PROBE_EVERY == 0 {
                return Some(entry.probe_turns.fetch_add(1, Ordering::Relaxed) as usize);
            }
            return None;
        }

        // Bounded insertion: if capacity is reached, use shared overflow state.
        if self.routes.len() >= MAX_TRACKED_ROUTES {
            let count = self.overflow.requests.fetch_add(1, Ordering::Relaxed) + 1;
            if count % SPEED_PROBE_EVERY == 0 {
                return Some(self.overflow.probe_turns.fetch_add(1, Ordering::Relaxed) as usize);
            }
            return None;
        }

        let entry = self.routes.entry(route_key.to_string()).or_default();
        let count = entry.requests.fetch_add(1, Ordering::Relaxed) + 1;
        if count % SPEED_PROBE_EVERY == 0 {
            return Some(entry.probe_turns.fetch_add(1, Ordering::Relaxed) as usize);
        }
        None
    }

    /// Return candidate indices ordered by Speed strategy with:
    /// - healthy candidates ahead of unhealthy candidates;
    /// - 10% tie-band preserving original order among near-fastest measured nodes;
    /// - periodic round-robin probing of unmeasured healthy probe-eligible nodes
    ///   (skipped when `affinity_pinned` is true so sticky conversations do not
    ///   burn probe turns).
    pub fn order_indices(
        &self,
        route_key: &str,
        candidates: &[SpeedCandidate],
        affinity_pinned: bool,
    ) -> Vec<usize> {
        let n = candidates.len();
        if n <= 1 {
            return (0..n).collect();
        }

        let mut measured_healthy: Vec<usize> = Vec::with_capacity(n);
        let mut unmeasured_healthy: Vec<usize> = Vec::with_capacity(n);
        let mut unhealthy: Vec<usize> = Vec::new();

        for (idx, c) in candidates.iter().enumerate() {
            if !c.healthy {
                unhealthy.push(idx);
            } else if c.measured && c.est_latency_ms.is_finite() && c.est_latency_ms > 0.0 {
                measured_healthy.push(idx);
            } else {
                unmeasured_healthy.push(idx);
            }
        }

        // Sort measured healthy candidates with 10% tie-band stability:
        // anyone within 1.10x of the fastest keeps their original relative order
        // at the front; slower candidates are sorted by estimated latency.
        if measured_healthy.len() > 1 {
            let min_lat = measured_healthy
                .iter()
                .map(|&i| candidates[i].est_latency_ms)
                .fold(f64::INFINITY, f64::min);
            let tie_cutoff = min_lat * SPEED_TIE_BAND_RATIO;

            let mut in_band: Vec<usize> = Vec::with_capacity(measured_healthy.len());
            let mut slower: Vec<usize> = Vec::new();
            for i in measured_healthy {
                if candidates[i].est_latency_ms <= tie_cutoff {
                    in_band.push(i);
                } else {
                    slower.push(i);
                }
            }
            slower.sort_by(|&a, &b| {
                candidates[a]
                    .est_latency_ms
                    .total_cmp(&candidates[b].est_latency_ms)
            });
            in_band.extend(slower);
            measured_healthy = in_band;
        }

        // Collect probe-eligible unmeasured healthy positions.
        let eligible_unmeasured_positions: Vec<usize> = unmeasured_healthy
            .iter()
            .enumerate()
            .filter_map(|(pos, &cand_idx)| {
                if candidates[cand_idx].probe_eligible {
                    Some(pos)
                } else {
                    None
                }
            })
            .collect();

        // Periodic cold-node probe when there is at least one probe-eligible
        // unmeasured healthy candidate and more than one healthy candidate overall.
        let total_healthy = measured_healthy.len() + unmeasured_healthy.len();
        let mut probed_idx: Option<usize> = None;
        if !affinity_pinned && !eligible_unmeasured_positions.is_empty() && total_healthy > 1 {
            if let Some(turn) = self.next_probe_turn(route_key) {
                // When all healthy nodes are unmeasured and >1 are eligible,
                // start rotation at offset 1 so the first probe does not no-op on idx 0.
                let offset = if measured_healthy.is_empty() && eligible_unmeasured_positions.len() > 1 {
                    1
                } else {
                    0
                };
                let pick_pos =
                    eligible_unmeasured_positions[(turn + offset) % eligible_unmeasured_positions.len()];
                probed_idx = Some(unmeasured_healthy.remove(pick_pos));
            }
        }

        let mut order = Vec::with_capacity(n);
        if let Some(p) = probed_idx {
            order.push(p);
        }
        order.extend(measured_healthy);
        order.extend(unmeasured_healthy);
        order.extend(unhealthy);
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(est_latency_ms: f64, measured: bool, healthy: bool) -> SpeedCandidate {
        SpeedCandidate {
            est_latency_ms,
            measured,
            healthy,
            probe_eligible: true,
        }
    }

    #[test]
    fn tie_band_preserves_order_within_10_percent() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![
            cand(105.0, true, true),
            cand(100.0, true, true),
            cand(250.0, true, true),
        ];
        assert_eq!(tracker.order_indices("m1", &cands, false), vec![0, 1, 2]);
    }

    #[test]
    fn outside_tie_band_sorts_fastest_first() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![cand(150.0, true, true), cand(100.0, true, true)];
        assert_eq!(tracker.order_indices("m2", &cands, false), vec![1, 0]);
    }

    #[test]
    fn probes_unmeasured_nodes_every_fifth_request_and_skips_affinity_pinned() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![
            cand(100.0, true, true),
            cand(800.0, false, true),
            cand(800.0, false, true),
        ];

        for _ in 0..10 {
            assert_eq!(tracker.order_indices("m3", &cands, true)[0], 0);
        }

        for _ in 0..4 {
            assert_eq!(tracker.order_indices("m3", &cands, false)[0], 0);
        }
        assert_eq!(tracker.order_indices("m3", &cands, false)[0], 1);

        for _ in 0..4 {
            assert_eq!(tracker.order_indices("m3", &cands, false)[0], 0);
        }
        assert_eq!(tracker.order_indices("m3", &cands, false)[0], 2);
    }

    #[test]
    fn all_unmeasured_first_probe_rotates_away_from_zero() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![cand(800.0, false, true), cand(800.0, false, true)];
        for _ in 0..4 {
            assert_eq!(tracker.order_indices("all-cold", &cands, false)[0], 0);
        }
        assert_eq!(tracker.order_indices("all-cold", &cands, false)[0], 1);
    }

    #[test]
    fn route_map_is_strictly_bounded_against_high_cardinality_dos() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![cand(100.0, true, true), cand(800.0, false, true)];
        for i in 0..(MAX_TRACKED_ROUTES + 200) {
            let _ = tracker.order_indices(&format!("attacker-model-{i}"), &cands, false);
        }
        assert!(tracker.tracked_route_count() <= MAX_TRACKED_ROUTES);
    }

    #[test]
    fn nan_and_zero_latencies_treated_as_unmeasured() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![
            cand(f64::NAN, true, true),
            cand(0.0, true, true),
            cand(120.0, true, true),
        ];
        assert_eq!(tracker.order_indices("nan", &cands, false)[0], 2);
    }

    #[test]
    fn unhealthy_candidates_always_trail() {
        let tracker = SpeedProbeTracker::new();
        let cands = vec![cand(50.0, true, false), cand(200.0, true, true)];
        assert_eq!(tracker.order_indices("m4", &cands, false), vec![1, 0]);
    }
}
