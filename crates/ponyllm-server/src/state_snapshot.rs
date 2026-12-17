//! Snapshot assembly and periodic saver extracted from `state.rs` so
//! `AppState` stays lean while persisting telemetry, per-key runtime state
//! (cooldowns / freezes / disabled reasons), and prompt-cache affinity.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::RwLock;
use ponyllm_core::pool::{
    HotCacheTracker, KeyPool, KeyRuntimeStateSnapshot, DEFAULT_SNAPSHOT_MAX_ENTRIES,
};
use ponyllm_core::telemetry::{
    ConnectivitySampler, MetricsCollector, StreamProjection, TimeseriesProjection,
};

use crate::telemetry_snapshot::{
    save_snapshot_with_live_cycles, window_usage_to_cycle_stats, KeyUsageCycleArchive,
    TelemetrySnapshot, SNAPSHOT_VERSION,
};

/// Composite key scoping runtime fault/cooldown state to `(provider, key_id)`
/// so identical `key_id` values across different providers never collide.
pub(crate) fn runtime_state_key(provider: &str, key_id: &str) -> String {
    format!("{provider}::{key_id}")
}

pub(crate) fn collect_live_key_cycles(
    pools: &RwLock<HashMap<String, Arc<KeyPool>>>,
    now_ms: u64,
) -> HashMap<String, KeyUsageCycleArchive> {
    let mut cycles = HashMap::new();
    let pool_map = pools.read();
    for pool in pool_map.values() {
        for key in pool.snapshot_keys() {
            let (window_5h, weekly, monthly) = key.usage_tracker.query_windows(now_ms);
            cycles.insert(
                key.id.clone(),
                KeyUsageCycleArchive {
                    window_5h: window_usage_to_cycle_stats(&window_5h),
                    weekly: window_usage_to_cycle_stats(&weekly),
                    monthly: window_usage_to_cycle_stats(&monthly),
                },
            );
        }
    }
    cycles
}

pub(crate) fn collect_live_key_usages_and_states(
    pools: &RwLock<HashMap<String, Arc<KeyPool>>>,
    pending_runtime_states: &RwLock<HashMap<String, KeyRuntimeStateSnapshot>>,
) -> (
    HashMap<String, ponyllm_core::pool::usage::KeyUsageStateSnapshot>,
    HashMap<String, KeyRuntimeStateSnapshot>,
) {
    let mut usages = HashMap::new();
    let mut runtime_states = HashMap::new();
    {
        let pool_map = pools.read();
        for (provider, pool) in pool_map.iter() {
            for key in pool.snapshot_keys() {
                usages.insert(key.id.clone(), key.usage_tracker.export_snapshot());
                if let Some(rt) = key.export_runtime_state() {
                    runtime_states.insert(runtime_state_key(provider, &key.id), rt);
                }
            }
        }
    }
    // Preserve still-unclaimed restored runtime states (e.g. if the periodic
    // saver fires before all pools finish `register_pool` on startup).
    // Live keys already claimed via `register_pool` were removed from pending,
    // so runtime clear_cooldown / clear_disabled still removes them from disk.
    {
        let pending = pending_runtime_states.read();
        for (k, v) in pending.iter() {
            runtime_states.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    (usages, runtime_states)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_telemetry_snapshot(
    timeseries: &TimeseriesProjection,
    metrics: &MetricsCollector,
    connectivity: &ConnectivitySampler,
    streams: &StreamProjection,
    pools: &RwLock<HashMap<String, Arc<KeyPool>>>,
    pending_runtime_states: &RwLock<HashMap<String, KeyRuntimeStateSnapshot>>,
    hot_cache: &HotCacheTracker,
) -> TelemetrySnapshot {
    let (key_usages, key_runtime_states) =
        collect_live_key_usages_and_states(pools, pending_runtime_states);
    TelemetrySnapshot {
        version: SNAPSHOT_VERSION,
        saved_at_ms: 0,
        timeseries: timeseries.snapshot_buckets(),
        metrics: metrics.snapshot_counters(),
        connectivity: connectivity.snapshot_state(),
        streams: streams.snapshot_nodes(),
        key_usages,
        pool_cycle_benchmark: Default::default(),
        key_runtime_states,
        hot_cache_entries: hot_cache.export_snapshot(DEFAULT_SNAPSHOT_MAX_ENTRIES),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_snapshot_saver(
    path: PathBuf,
    timeseries: Arc<TimeseriesProjection>,
    metrics: Arc<MetricsCollector>,
    connectivity: Arc<ConnectivitySampler>,
    streams: Arc<StreamProjection>,
    pools: Arc<RwLock<HashMap<String, Arc<KeyPool>>>>,
    pending_runtime_states: Arc<RwLock<HashMap<String, KeyRuntimeStateSnapshot>>>,
    hot_cache: Arc<HotCacheTracker>,
) {
    std::thread::Builder::new()
        .name("ponyllm-telemetry-snapshot".to_string())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let snap = build_telemetry_snapshot(
                &timeseries,
                &metrics,
                &connectivity,
                &streams,
                &pools,
                &pending_runtime_states,
                &hot_cache,
            );
            let live_cycles = collect_live_key_cycles(&pools, now_ms);
            if let Err(e) = save_snapshot_with_live_cycles(&path, &snap, live_cycles) {
                tracing::warn!("telemetry snapshot save failed: {}", e);
            }
        })
        .ok();
}
