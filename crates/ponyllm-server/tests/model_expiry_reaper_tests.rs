use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, Utc};
use parking_lot::Mutex;
use ponyllm_config::{
    AggregateModelSpec, ConfigFile, KeySection, ModelConfig, ModelLifecycleConfig, ProviderSection,
};
use ponyllm_core::pool::{BillingMode, ModelTier};
use ponyllm_server::admin_store::{
    ConfigStore, ConfigStoreError, ConfigVersion, FileConfigStore, StoreResult,
};
use ponyllm_server::model_lifecycle::{is_due_for_reap, reap_expired_models_once};
use ponyllm_server::{AppState, GatewayConfig, ModelSpec, ProviderConfig};

fn make_provider_and_gw(
    file: &ConfigFile,
    admin_write_enabled: bool,
) -> GatewayConfig {
    let mut gw = GatewayConfig::default();
    gw.admin_write_enabled = admin_write_enabled;
    gw.model_lifecycle = file.model_lifecycle.clone();
    gw.aggregate_models = file.gateway.aggregate_models.clone();
    for (p_name, p_sec) in &file.providers {
        let model_specs = p_sec
            .model_configs
            .iter()
            .map(|mc| ModelSpec {
                name: mc.name.clone(),
                tier: mc.tier,
                expires_at: mc.expires_at.clone(),
                lifecycle_note: mc.lifecycle_note.clone(),
                fallbacks: mc.fallbacks.clone(),
                ..Default::default()
            })
            .collect();
        gw.providers.insert(
            p_name.clone(),
            ProviderConfig {
                base_url: p_sec.base_url.clone(),
                default_model: p_sec.default_model.clone(),
                models: p_sec.models.clone(),
                model_specs,
                ..Default::default()
            },
        );
    }
    gw
}

#[test]
fn is_due_for_reap_respects_grace_period() {
    let now = Utc::now();
    let expired_1h_ago = (now - Duration::hours(1)).to_rfc3339();
    let expired_25h_ago = (now - Duration::hours(25)).to_rfc3339();
    let future = (now + Duration::hours(2)).to_rfc3339();

    assert!(!is_due_for_reap(Some(&expired_1h_ago), 24, now));
    assert!(is_due_for_reap(Some(&expired_25h_ago), 24, now));
    assert!(!is_due_for_reap(Some(&future), 24, now));
    assert!(!is_due_for_reap(None, 24, now));
    assert!(!is_due_for_reap(Some("corrupt"), 24, now));
    // Zero grace period reaps immediately once expired
    assert!(is_due_for_reap(Some(&expired_1h_ago), 0, now));
}

#[tokio::test]
async fn reaper_respects_grace_and_reaps_post_grace_with_cleanup_and_audit() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let now = Utc::now();
    let due_ts = (now - Duration::hours(30)).to_rfc3339();
    let grace_ts = (now - Duration::hours(2)).to_rfc3339();

    let mut file = ConfigFile::default();
    file.gateway.admin_write_enabled = true;
    file.model_lifecycle = ModelLifecycleConfig {
        expiry_grace_hours: 24,
        expiry_reap_interval_mins: 15,
        cascade_delete_empty_provider: false,
        ..Default::default()
    };
    file.gateway.aggregate_models = vec![
        AggregateModelSpec {
            name: "aggr-mixed".to_string(),
            chain: vec!["prov-a/old-free".to_string(), "prov-a/keep-model".to_string()],
            cooldown_secs: 90,
        },
        AggregateModelSpec {
            name: "aggr-only-dead".to_string(),
            chain: vec!["prov-a/old-free".to_string()],
            cooldown_secs: 90,
        },
    ];

    file.providers.insert(
        "prov-a".to_string(),
        ProviderSection {
            base_url: "https://api.a.example/v1".to_string(),
            default_model: "old-free".to_string(),
            billing_mode: BillingMode::Metered,
            models: vec![
                "old-free".to_string(),
                "grace-free".to_string(),
                "keep-model".to_string(),
            ],
            model_configs: vec![
                ModelConfig {
                    name: "old-free".to_string(),
                    tier: ModelTier::Standard,
                    expires_at: Some(due_ts.clone()),
                    lifecycle_note: Some("promo ended".to_string()),
                    ..Default::default()
                },
                ModelConfig {
                    name: "grace-free".to_string(),
                    tier: ModelTier::Standard,
                    expires_at: Some(grace_ts.clone()),
                    ..Default::default()
                },
                ModelConfig {
                    name: "keep-model".to_string(),
                    tier: ModelTier::Standard,
                    fallbacks: vec!["old-free".to_string(), "grace-free".to_string()],
                    ..Default::default()
                },
            ],
            keys: vec![KeySection::new("k1", "sk-123456", 1, 10)],
            ..Default::default()
        },
    );
    file.save_to_path(config_path.to_str().unwrap()).unwrap();

    let gw = make_provider_and_gw(&file, true);
    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw).with_config_store(store.clone()));

    let report = reap_expired_models_once(&state, now).await.unwrap();
    assert!(report.skipped_reason.is_none());
    assert_eq!(report.reaped.len(), 1);
    assert_eq!(report.reaped[0].provider, "prov-a");
    assert_eq!(report.reaped[0].model, "old-free");
    assert!(report.removed_providers.is_empty());

    // Verify disk TOML state
    let (reloaded, _) = store.load().await.unwrap();
    assert_eq!(reloaded.config_version, 1);
    let p_a = &reloaded.providers["prov-a"];
    assert!(!p_a.models.contains(&"old-free".to_string()));
    assert!(p_a.models.contains(&"grace-free".to_string()));
    assert!(p_a.models.contains(&"keep-model".to_string()));
    assert_eq!(p_a.default_model, "grace-free");
    let keep = p_a
        .model_configs
        .iter()
        .find(|m| m.name == "keep-model")
        .unwrap();
    assert_eq!(keep.fallbacks, vec!["grace-free".to_string()]);
    assert_eq!(reloaded.gateway.aggregate_models.len(), 1);
    assert_eq!(reloaded.gateway.aggregate_models[0].name, "aggr-mixed");
    assert_eq!(
        reloaded.gateway.aggregate_models[0].chain,
        vec!["prov-a/keep-model".to_string()]
    );

    // Verify in-memory AppState mirrored immediately
    {
        let cfg = state.config.read();
        let p = &cfg.providers["prov-a"];
        assert!(!p.models.contains(&"old-free".to_string()));
        assert_eq!(p.default_model, "grace-free");
        let keep_mem = p.model_specs.iter().find(|m| m.name == "keep-model").unwrap();
        assert_eq!(keep_mem.fallbacks, vec!["grace-free".to_string()]);
        assert_eq!(cfg.aggregate_models.len(), 1);
    }

    // Verify audit JSONL was written with actor system:model-expiry-reaper
    let audit_files: Vec<_> = std::fs::read_dir(temp_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|s| s.starts_with("admin-audit-") && s.ends_with(".jsonl"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(audit_files.len(), 1);
    let audit_content = std::fs::read_to_string(audit_files[0].path()).unwrap();
    assert!(audit_content.contains("model.expiry_reap"));
    assert!(audit_content.contains("system:model-expiry-reaper"));
    assert!(audit_content.contains("prov-a/old-free"));

    // Second pass immediately has nothing due
    let report2 = reap_expired_models_once(&state, now).await.unwrap();
    assert_eq!(report2.skipped_reason, Some("nothing_due"));
}

#[tokio::test]
async fn reaper_cascade_deletes_only_newly_emptied_provider() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let now = Utc::now();
    let due_ts = (now - Duration::hours(48)).to_rfc3339();

    let mut file = ConfigFile::default();
    file.gateway.admin_write_enabled = true;
    file.model_lifecycle.expiry_grace_hours = 24;
    file.model_lifecycle.cascade_delete_empty_provider = true;

    file.providers.insert(
        "ephemeral-prov".to_string(),
        ProviderSection {
            base_url: "https://api.e.example/v1".to_string(),
            default_model: "only-model".to_string(),
            models: vec!["only-model".to_string()],
            model_configs: vec![ModelConfig {
                name: "only-model".to_string(),
                expires_at: Some(due_ts),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    file.providers.insert(
        "already-empty-prov".to_string(),
        ProviderSection {
            base_url: "https://api.empty.example/v1".to_string(),
            ..Default::default()
        },
    );
    file.save_to_path(config_path.to_str().unwrap()).unwrap();

    let gw = make_provider_and_gw(&file, true);
    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw).with_config_store(store.clone()));

    let report = reap_expired_models_once(&state, now).await.unwrap();
    assert_eq!(report.removed_providers, vec!["ephemeral-prov".to_string()]);

    let (reloaded, _) = store.load().await.unwrap();
    assert!(!reloaded.providers.contains_key("ephemeral-prov"));
    // Untouched empty provider must NOT be deleted
    assert!(reloaded.providers.contains_key("already-empty-prov"));
    assert!(!state.config.read().providers.contains_key("ephemeral-prov"));
}

struct ConflictOnceStore {
    inner: Mutex<ConfigFile>,
    remaining_conflicts: AtomicU32,
}

#[async_trait]
impl ConfigStore for ConflictOnceStore {
    async fn load(&self) -> StoreResult<(ConfigFile, ConfigVersion)> {
        let cfg = self.inner.lock().clone();
        let ver = ConfigVersion::Kubernetes(format!("rv-{}", cfg.config_version));
        Ok((cfg, ver))
    }

    async fn save(&self, config: &ConfigFile, version: &ConfigVersion) -> StoreResult<()> {
        if self.remaining_conflicts.load(Ordering::SeqCst) > 0 {
            self.remaining_conflicts.fetch_sub(1, Ordering::SeqCst);
            return Err(ConfigStoreError::Conflict {
                expected: Some(version.clone()),
                current: Some(ConfigVersion::Kubernetes("rv-newer".to_string())),
            });
        }
        *self.inner.lock() = config.clone();
        Ok(())
    }
}

#[tokio::test]
async fn reaper_retries_on_cas_conflict_and_succeeds() {
    let now = Utc::now();
    let due_ts = (now - Duration::hours(30)).to_rfc3339();

    let mut file = ConfigFile::default();
    file.gateway.admin_write_enabled = true;
    file.providers.insert(
        "k8s-prov".to_string(),
        ProviderSection {
            base_url: "https://api.k8s.example/v1".to_string(),
            default_model: "temp-model".to_string(),
            models: vec!["temp-model".to_string()],
            model_configs: vec![ModelConfig {
                name: "temp-model".to_string(),
                expires_at: Some(due_ts),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let gw = make_provider_and_gw(&file, true);
    let store = Arc::new(ConflictOnceStore {
        inner: Mutex::new(file),
        remaining_conflicts: AtomicU32::new(1),
    });
    let state = Arc::new(AppState::new(gw).with_config_store(store.clone()));

    let report = reap_expired_models_once(&state, now).await.unwrap();
    assert_eq!(report.cas_retries, 1);
    assert_eq!(report.reaped.len(), 1);
    assert!(store.inner.lock().providers["k8s-prov"].models.is_empty());
}

#[tokio::test]
async fn reaper_skips_cleanly_when_readonly_or_no_store() {
    let now = Utc::now();
    let due_ts = (now - Duration::hours(30)).to_rfc3339();
    let mut providers = HashMap::new();
    providers.insert(
        "p".to_string(),
        ProviderConfig {
            base_url: "https://api.example/v1".to_string(),
            default_model: "m".to_string(),
            models: vec!["m".to_string()],
            model_specs: vec![ModelSpec {
                name: "m".to_string(),
                expires_at: Some(due_ts),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    // 1. No ConfigStore
    let gw = GatewayConfig {
        admin_write_enabled: true,
        providers: providers.clone(),
        ..Default::default()
    };
    let state_no_store = Arc::new(AppState::new(gw));
    let r1 = reap_expired_models_once(&state_no_store, now).await.unwrap();
    assert_eq!(r1.skipped_reason, Some("no_config_store"));

    // 2. admin_write_enabled = false
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    ConfigFile::default()
        .save_to_path(config_path.to_str().unwrap())
        .unwrap();
    let gw_ro = GatewayConfig {
        admin_write_enabled: false,
        providers,
        ..Default::default()
    };
    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state_ro = Arc::new(AppState::new(gw_ro).with_config_store(store));
    let r2 = reap_expired_models_once(&state_ro, now).await.unwrap();
    assert_eq!(r2.skipped_reason, Some("admin_write_disabled"));
}

#[tokio::test]
async fn reaper_cascade_purges_runtime_pools_and_rechecks_persisted_gates() {
    use ponyllm_core::pool::{ApiKeyEntry, KeyPool, RoutingStrategy};

    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let now = Utc::now();
    let due_ts = (now - Duration::hours(48)).to_rfc3339();

    let mut file = ConfigFile::default();
    file.gateway.admin_write_enabled = true;
    file.model_lifecycle.expiry_grace_hours = 24;
    file.model_lifecycle.cascade_delete_empty_provider = true;
    file.providers.insert(
        "ephem".to_string(),
        ProviderSection {
            base_url: "https://api.ephem.example/v1".to_string(),
            default_model: "only-m".to_string(),
            models: vec!["only-m".to_string()],
            model_configs: vec![ModelConfig {
                name: "only-m".to_string(),
                expires_at: Some(due_ts.clone()),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    file.save_to_path(config_path.to_str().unwrap()).unwrap();

    let gw = make_provider_and_gw(&file, true);
    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw).with_config_store(store.clone()));
    let pool = Arc::new(KeyPool::new("ephem", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-secret", 1, 10));
    state.register_pool("ephem", pool);
    assert!(state.pools.read().contains_key("ephem"));

    // First test: persisted file has admin_write_enabled = false even if memory is true
    let mut ro_file = file.clone();
    ro_file.gateway.admin_write_enabled = false;
    ro_file.save_to_path(config_path.to_str().unwrap()).unwrap();
    let r_ro = reap_expired_models_once(&state, now).await.unwrap();
    assert_eq!(r_ro.skipped_reason, Some("admin_write_disabled"));
    assert!(state.pools.read().contains_key("ephem"));

    // Restore admin_write_enabled = true on disk and reap: pool must be purged
    file.save_to_path(config_path.to_str().unwrap()).unwrap();
    let r_ok = reap_expired_models_once(&state, now).await.unwrap();
    assert_eq!(r_ok.removed_providers, vec!["ephem".to_string()]);
    assert!(
        !state.pools.read().contains_key("ephem"),
        "cascade-deleted provider key pool must be purged from memory"
    );
}

#[tokio::test]
async fn reaper_skips_when_disabled_or_draining_and_preserves_cross_provider_fallback() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let now = Utc::now();
    let due_ts = (now - Duration::hours(48)).to_rfc3339();

    let mut file = ConfigFile::default();
    file.gateway.admin_write_enabled = true;
    file.providers.insert(
        "prov-a".to_string(),
        ProviderSection {
            base_url: "https://api.a.example/v1".to_string(),
            default_model: "shared-m".to_string(),
            models: vec!["shared-m".to_string()],
            model_configs: vec![ModelConfig {
                name: "shared-m".to_string(),
                expires_at: Some(due_ts),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    file.providers.insert(
        "prov-b".to_string(),
        ProviderSection {
            base_url: "https://api.b.example/v1".to_string(),
            default_model: "shared-m".to_string(),
            models: vec!["shared-m".to_string(), "caller-m".to_string()],
            model_configs: vec![
                ModelConfig {
                    name: "shared-m".to_string(),
                    ..Default::default()
                },
                ModelConfig {
                    name: "caller-m".to_string(),
                    fallbacks: vec!["shared-m".to_string()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    file.save_to_path(config_path.to_str().unwrap()).unwrap();

    // 1. Disabled via interval = 0
    let mut gw_disabled = make_provider_and_gw(&file, true);
    gw_disabled.model_lifecycle.expiry_reap_interval_mins = 0;
    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state_disabled = Arc::new(AppState::new(gw_disabled).with_config_store(store.clone()));
    assert_eq!(
        reap_expired_models_once(&state_disabled, now)
            .await
            .unwrap()
            .skipped_reason,
        Some("reaper_disabled")
    );

    // 2. Reaping prov-a/shared-m preserves caller-m fallback because prov-b/shared-m still exists
    let gw = make_provider_and_gw(&file, true);
    let state = Arc::new(AppState::new(gw).with_config_store(store.clone()));
    let report = reap_expired_models_once(&state, now).await.unwrap();
    assert_eq!(report.reaped.len(), 1);
    let (reloaded, _) = store.load().await.unwrap();
    let caller = reloaded.providers["prov-b"]
        .model_configs
        .iter()
        .find(|m| m.name == "caller-m")
        .unwrap();
    assert_eq!(caller.fallbacks, vec!["shared-m".to_string()]);
}
