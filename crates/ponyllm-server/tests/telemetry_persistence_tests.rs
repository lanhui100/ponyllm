//! Tests for dashboard telemetry persistence and snapshot discovery.

use ponyllm_server::telemetry_snapshot::snapshot_path_for_config;
use std::path::{Path, PathBuf};

#[test]
fn test_snapshot_path_env_and_explicit_precedence() {
    // 1. Explicit path parameter has highest priority
    let explicit = Some("/tmp/explicit-telemetry.json");
    let path = snapshot_path_for_config(explicit, Some("/tmp/elog"), Some(Path::new("/etc/ponyllm/config.toml")));
    assert_eq!(path, Some(PathBuf::from("/tmp/explicit-telemetry.json")));

    // 2. Event log dir has next priority if explicit is None
    let path2 = snapshot_path_for_config(None, Some("/tmp/elog"), Some(Path::new("/etc/ponyllm/config.toml")));
    assert_eq!(path2, Some(PathBuf::from("/tmp/elog/telemetry-snapshot.json")));

    // 3. Fallback to config path parent
    let path3 = snapshot_path_for_config(None, None, Some(Path::new("/custom/dir/ponyllm.toml")));
    assert_eq!(path3, Some(PathBuf::from("/custom/dir/telemetry-snapshot.json")));
}

#[test]
fn test_snapshot_restore_roundtrip_preserves_history_and_tokens() {
    use ponyllm_core::telemetry::HourlyBucket;
    use ponyllm_server::telemetry_snapshot::{load_snapshot, save_snapshot_with_live_cycles, TelemetrySnapshot, SNAPSHOT_VERSION};
    use std::collections::{BTreeMap, HashMap};

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let snap_path = temp_dir.path().join("telemetry-snapshot.json");

    let mut timeseries = BTreeMap::new();
    let mut b1 = HourlyBucket::default();
    b1.start_ms = 1700000000000;
    b1.total_requests = 42;
    b1.prompt_tokens = 1000;
    b1.completion_tokens = 500;
    timeseries.insert(1700000000000, b1);

    let snap = TelemetrySnapshot {
        version: SNAPSHOT_VERSION,
        saved_at_ms: 1700000005000,
        timeseries,
        ..Default::default()
    };

    save_snapshot_with_live_cycles(&snap_path, &snap, HashMap::new()).expect("save snapshot");

    let loaded = load_snapshot(&snap_path).expect("load snapshot");
    assert_eq!(loaded.timeseries.len(), 1);
    let loaded_b = loaded.timeseries.get(&1700000000000).expect("bucket");
    assert_eq!(loaded_b.total_requests, 42);
    assert_eq!(loaded_b.prompt_tokens, 1000);
    assert_eq!(loaded_b.completion_tokens, 500);
}

#[test]
fn test_key_runtime_state_and_hot_cache_persist_across_restart() {
    use ponyllm_server::{AppState, GatewayConfig};
    use std::sync::Arc;
    use ponyllm_core::pool::{
        ApiKeyEntry, CooldownReason, KeyPool, KeyState, PoolErrorType, RoutingStrategy,
    };

    let dir = tempfile::tempdir().unwrap();
    let snap_path = dir.path().join("telemetry_snapshot.json");

    let mut cfg = GatewayConfig::default();
    cfg.telemetry_snapshot_path = Some(snap_path.to_string_lossy().into_owned());

    let state1 = AppState::new(cfg.clone());
    let pool1 = Arc::new(KeyPool::new("deepseek", RoutingStrategy::RoundRobin));
    pool1.add_key(ApiKeyEntry::new("k-frozen", "sk-1", 1, 1));
    pool1.add_key(ApiKeyEntry::new("k-disabled", "sk-2", 1, 1));
    pool1.add_key(ApiKeyEntry::new("k-active", "sk-3", 1, 1));
    pool1.record_error(
        "k-frozen",
        PoolErrorType::AccountEligibility {
            reason: Some("Your current account is not eligible for Gemini Code Assist".into()),
        },
    );
    pool1.record_error("k-disabled", PoolErrorType::PolicyViolation);
    state1.register_pool("deepseek", pool1);

    let prompt = "x".repeat(2048);
    state1.hot_cache.record_dispatch(&prompt, "deepseek");
    state1.save_telemetry_snapshot().unwrap();

    // Simulate process restart with fresh AppState reading the same snapshot.
    let state2 = AppState::new(cfg);
    assert_eq!(
        state2.hot_cache.probe_cached_provider(&prompt).as_deref(),
        Some("deepseek")
    );

    let pool2 = Arc::new(KeyPool::new("deepseek", RoutingStrategy::RoundRobin));
    pool2.add_key(ApiKeyEntry::new("k-frozen", "sk-1", 1, 1));
    pool2.add_key(ApiKeyEntry::new("k-disabled", "sk-2", 1, 1));
    pool2.add_key(ApiKeyEntry::new("k-active", "sk-3", 1, 1));
    state2.register_pool("deepseek", pool2.clone());

    assert_eq!(pool2.get_key_status("k-frozen"), Some(KeyState::CoolingDown));
    assert_eq!(
        pool2.key_cooldown_reason("k-frozen"),
        Some(CooldownReason::Eligibility)
    );
    assert_eq!(pool2.get_key_status("k-disabled"), Some(KeyState::Disabled));
    assert_eq!(pool2.get_key_status("k-active"), Some(KeyState::Active));
}

#[test]
fn test_runtime_state_persistence_scrubs_secrets_and_isolates_providers() {
    use ponyllm_core::pool::{ApiKeyEntry, KeyPool, KeyState, PoolErrorType, RoutingStrategy};
    use ponyllm_server::{AppState, GatewayConfig};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let snap_path = dir.path().join("telemetry_snapshot.json");
    let mut cfg = GatewayConfig::default();
    cfg.telemetry_snapshot_path = Some(snap_path.to_string_lossy().into_owned());

    let state1 = AppState::new(cfg.clone());
    let pool_a = Arc::new(KeyPool::new("provider-a", RoutingStrategy::RoundRobin));
    pool_a.add_key(ApiKeyEntry::new("shared-id", "sk-secret-aaaa111122223333", 1, 1));
    let pool_b = Arc::new(KeyPool::new("provider-b", RoutingStrategy::RoundRobin));
    pool_b.add_key(ApiKeyEntry::new("shared-id", "sk-secret-bbbb444455556666", 1, 1));
    // Trigger AuthInvalid with an echoed secret in upstream body on provider-b ONLY.
    pool_b.record_error(
        "shared-id",
        PoolErrorType::AuthInvalid {
            reason: Some("Invalid key sk-secret-bbbb444455556666 Bearer ya29.secret_oauth_token_12345".into()),
        },
    );
    state1.register_pool("provider-a", pool_a);
    state1.register_pool("provider-b", pool_b);
    state1.save_telemetry_snapshot().unwrap();

    // Verify no raw secrets appear on disk.
    let raw_json = std::fs::read_to_string(&snap_path).unwrap();
    assert!(!raw_json.contains("sk-secret-bbbb444455556666"));
    assert!(!raw_json.contains("ya29.secret_oauth_token_12345"));

    // Restart and register provider-a FIRST, save snapshot before provider-b registers,
    // then register provider-b — verifying both isolation and partial-startup preservation.
    let state2 = AppState::new(cfg);
    let pool_a2 = Arc::new(KeyPool::new("provider-a", RoutingStrategy::RoundRobin));
    pool_a2.add_key(ApiKeyEntry::new("shared-id", "sk-secret-aaaa111122223333", 1, 1));
    state2.register_pool("provider-a", pool_a2.clone());
    assert_eq!(pool_a2.get_key_status("shared-id"), Some(KeyState::Active));

    // Saving mid-startup must NOT wipe provider-b's unclaimed runtime state.
    state2.save_telemetry_snapshot().unwrap();
    let mid_json = std::fs::read_to_string(&snap_path).unwrap();
    assert!(mid_json.contains("provider-b::shared-id"));

    let pool_b2 = Arc::new(KeyPool::new("provider-b", RoutingStrategy::RoundRobin));
    pool_b2.add_key(ApiKeyEntry::new("shared-id", "sk-secret-bbbb444455556666", 1, 1));
    state2.register_pool("provider-b", pool_b2.clone());
    assert_eq!(pool_b2.get_key_status("shared-id"), Some(KeyState::Disabled));
}
