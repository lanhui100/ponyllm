//! Model lifecycle governance background tasks (Phase 3: Expiry Reaper).
//!
//! Periodically reaps models whose `expires_at + expiry_grace_hours <= now`
//! from persistent configuration (`ConfigStore`) and live `AppState`, with:
//! - Optimistic concurrency (`ConfigStore::save` CAS retry up to 3 attempts)
//! - In-process serialization via `AppState::admin_write_lock`
//! - Optional cross-replica PostgreSQL advisory lock (`ponyllm-model-expiry-reaper`)
//!   when `PONYLLM_LOCK_DATABASE_URL` is set
//! - Dangling reference cleanup (`fallbacks`, `aggregate_models`, `default_model`)
//! - Optional `cascade_delete_empty_provider` (default `false`)
//! - Append-only admin audit trail (`actor: "system:model-expiry-reaper"`)
//! - Clean skip when `ConfigStore` is absent, `admin_write_enabled` is false,
//!   or the server is draining.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::admin_audit::{append_admin_audit, now_ms, AdminAuditRecord};
use crate::admin_store::ConfigStoreError;
use crate::state::AppState;

const REAPER_LOCK_KEY: &str = "ponyllm-model-expiry-reaper";
const MAX_CAS_ATTEMPTS: u32 = 3;

/// Summary of a single reaped model entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReapedModel {
    pub provider: String,
    pub model: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_note: Option<String>,
}

/// Outcome of one expiry reaper pass.
#[derive(Debug, Clone, Default)]
pub struct ExpiryReapReport {
    pub reaped: Vec<ReapedModel>,
    pub removed_providers: Vec<String>,
    pub cas_retries: u32,
    pub skipped_reason: Option<&'static str>,
}

/// Returns true when `expires_at` is a valid RFC 3339 timestamp and
/// `now >= expires_at + grace_hours`.
pub fn is_due_for_reap(expires_at: Option<&str>, grace_hours: u64, now: DateTime<Utc>) -> bool {
    let Some(raw) = expires_at else {
        return false;
    };
    let Ok(exp) = ponyllm_config::parse_expires_at(raw) else {
        return false;
    };
    let grace = chrono::Duration::hours(grace_hours.min(24 * 365 * 10) as i64);
    now >= exp + grace
}

/// Best-effort cross-replica PG advisory lock guard for the expiry reaper.
/// Returns `Ok(Some(client))` if acquired, `Ok(None)` if another replica holds
/// it (caller should skip this tick), or falls back to `Ok(None)` / local CAS
/// when PG is not configured.
struct PgReaperLockGuard {
    client: tokio_postgres::Client,
}

impl PgReaperLockGuard {
    async fn try_acquire() -> Option<Result<Self, ()>> {
        let (dsn, sslmode) = crate::pg_conn::lock_db_env()?;
        let client = match crate::pg_conn::connect_lock_db(&dsn, &sslmode, "expiry reaper").await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "expiry reaper PG lock connect failed; falling back to ConfigStore CAS");
                return None;
            }
        };
        let row = match tokio::time::timeout(
            Duration::from_secs(5),
            client.query_one("SELECT pg_try_advisory_lock(hashtext($1))", &[&REAPER_LOCK_KEY]),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "expiry reaper pg_try_advisory_lock failed; falling back to ConfigStore CAS");
                return None;
            }
            Err(_) => {
                tracing::warn!("expiry reaper pg_try_advisory_lock timed out; falling back to ConfigStore CAS");
                return None;
            }
        };
        let acquired: bool = row.get(0);
        if acquired {
            Some(Ok(Self { client }))
        } else {
            Some(Err(()))
        }
    }

    async fn release(self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            self.client.execute(
                "SELECT pg_advisory_unlock(hashtext($1))",
                &[&REAPER_LOCK_KEY],
            ),
        )
        .await;
    }
}

/// Execute a single pass of the expired-model reaper.
pub async fn reap_expired_models_once(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
) -> Result<ExpiryReapReport, String> {
    if *state.shutdown_rx.borrow() {
        return Ok(ExpiryReapReport {
            skipped_reason: Some("draining"),
            ..Default::default()
        });
    }

    let Some(ref store) = state.config_store else {
        return Ok(ExpiryReapReport {
            skipped_reason: Some("no_config_store"),
            ..Default::default()
        });
    };

    let (admin_write_enabled, lifecycle_cfg, has_due_in_memory) = {
        let cfg = state.config.read();
        let grace_hours = cfg.model_lifecycle.expiry_grace_hours;
        let due = cfg.providers.values().any(|p| {
            p.model_specs
                .iter()
                .any(|m| is_due_for_reap(m.expires_at.as_deref(), grace_hours, now))
        });
        (cfg.admin_write_enabled, cfg.model_lifecycle.clone(), due)
    };

    if !admin_write_enabled {
        return Ok(ExpiryReapReport {
            skipped_reason: Some("admin_write_disabled"),
            ..Default::default()
        });
    }

    if lifecycle_cfg.expiry_reap_interval_mins == 0 {
        return Ok(ExpiryReapReport {
            skipped_reason: Some("reaper_disabled"),
            ..Default::default()
        });
    }

    if !has_due_in_memory {
        return Ok(ExpiryReapReport {
            skipped_reason: Some("nothing_due"),
            ..Default::default()
        });
    }

    // Optional cross-replica PG advisory lock: if another replica holds it,
    // skip this tick cleanly. If PG is not configured or unreachable, proceed
    // with ConfigStore CAS + local admin_write_lock.
    let pg_guard = match PgReaperLockGuard::try_acquire().await {
        Some(Ok(g)) => Some(g),
        Some(Err(())) => {
            return Ok(ExpiryReapReport {
                skipped_reason: Some("lock_held_by_peer"),
                ..Default::default()
            });
        }
        None => None,
    };

    let result = reap_with_cas_retries(state, store, now).await;

    if let Some(guard) = pg_guard {
        guard.release().await;
    }

    result
}

async fn reap_with_cas_retries(
    state: &Arc<AppState>,
    store: &Arc<dyn crate::admin_store::ConfigStore>,
    now: DateTime<Utc>,
) -> Result<ExpiryReapReport, String> {
    let mut cas_retries: u32 = 0;

    for attempt in 0..MAX_CAS_ATTEMPTS {
        let _write_guard = state.admin_write_lock.lock().await;

        let (mut file, store_version) = store
            .load()
            .await
            .map_err(|e| format!("failed to load config for expiry reap: {e}"))?;

        if !file.gateway.admin_write_enabled {
            return Ok(ExpiryReapReport {
                cas_retries,
                skipped_reason: Some("admin_write_disabled"),
                ..Default::default()
            });
        }
        if file.model_lifecycle.expiry_reap_interval_mins == 0 {
            return Ok(ExpiryReapReport {
                cas_retries,
                skipped_reason: Some("reaper_disabled"),
                ..Default::default()
            });
        }

        let grace_hours = file.model_lifecycle.expiry_grace_hours;
        let cascade_empty = file.model_lifecycle.cascade_delete_empty_provider;

        let mut reaped: Vec<ReapedModel> = Vec::new();
        let mut touched_providers: HashSet<String> = HashSet::new();

        // Deterministic provider iteration order
        let mut provider_names: Vec<String> = file.providers.keys().cloned().collect();
        provider_names.sort();

        for prov_name in &provider_names {
            let Some(p_sec) = file.providers.get_mut(prov_name) else {
                continue;
            };
            let mut due_names: HashSet<String> = HashSet::new();
            for m_cfg in &p_sec.model_configs {
                if is_due_for_reap(m_cfg.expires_at.as_deref(), grace_hours, now) {
                    due_names.insert(m_cfg.name.clone());
                    reaped.push(ReapedModel {
                        provider: prov_name.clone(),
                        model: m_cfg.name.clone(),
                        expires_at: m_cfg.expires_at.clone().unwrap_or_default(),
                        lifecycle_note: m_cfg.lifecycle_note.clone(),
                    });
                }
            }
            if due_names.is_empty() {
                continue;
            }
            touched_providers.insert(prov_name.clone());
            p_sec.model_configs.retain(|m| !due_names.contains(&m.name));
            p_sec.models.retain(|m| !due_names.contains(m));
            if due_names.contains(&p_sec.default_model) {
                p_sec.default_model = p_sec
                    .models
                    .first()
                    .cloned()
                    .or_else(|| p_sec.model_configs.first().map(|m| m.name.clone()))
                    .unwrap_or_default();
            }
        }

        if reaped.is_empty() {
            return Ok(ExpiryReapReport {
                cas_retries,
                skipped_reason: Some("nothing_due"),
                ..Default::default()
            });
        }

        // Optional cascade delete for providers that became empty because of this reap
        let mut removed_providers: Vec<String> = Vec::new();
        if cascade_empty {
            let mut to_remove: Vec<String> = touched_providers
                .iter()
                .filter(|p| {
                    file.providers
                        .get(*p)
                        .map(|sec| sec.models.is_empty() && sec.model_configs.is_empty())
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            to_remove.sort();
            for p_name in to_remove {
                file.providers.remove(&p_name);
                removed_providers.push(p_name);
            }
        }

        // Compute remaining live model names across all providers for dangling ref cleanup
        let remaining_models: HashSet<String> = file
            .providers
            .values()
            .flat_map(|p| {
                p.models
                    .iter()
                    .chain(p.model_configs.iter().map(|m| &m.name))
                    .cloned()
            })
            .collect();

        let reaped_pairs: HashSet<(String, String)> = reaped
            .iter()
            .map(|r| (r.provider.clone(), r.model.clone()))
            .collect();
        let reaped_names: HashSet<String> = reaped.iter().map(|r| r.model.clone()).collect();

        // Strip dangling fallbacks referencing models that no longer exist on any provider
        for p_sec in file.providers.values_mut() {
            for m_cfg in &mut p_sec.model_configs {
                m_cfg
                    .fallbacks
                    .retain(|fb| !reaped_names.contains(fb) || remaining_models.contains(fb));
            }
        }

        // Strip reaped provider/model entries from aggregate_models chains
        for aggr in &mut file.gateway.aggregate_models {
            aggr.chain.retain(|entry| {
                if let Some((prov, model)) = entry.split_once('/') {
                    !reaped_pairs.contains(&(prov.trim().to_string(), model.trim().to_string()))
                } else {
                    !reaped_names.contains(entry.trim()) || remaining_models.contains(entry.trim())
                }
            });
        }
        file.gateway.aggregate_models.retain(|a| !a.chain.is_empty());

        let version_before = file.config_version;
        file.config_version = file.config_version.saturating_add(1);
        let version_after = file.config_version;

        match store.save(&file, &store_version).await {
            Ok(()) => {
                // Mirror deletions into live in-memory AppState immediately
                sync_reap_to_memory(
                    state,
                    &reaped_pairs,
                    &reaped_names,
                    &remaining_models,
                    &removed_providers,
                );

                // Append audit record when filesystem-backed
                if let Some(config_dir) = store.config_dir() {
                    let target = reaped
                        .iter()
                        .map(|r| format!("{}/{}", r.provider, r.model))
                        .collect::<Vec<_>>()
                        .join(",");
                    append_admin_audit(
                        &config_dir,
                        &AdminAuditRecord {
                            ts_ms: now_ms(),
                            action: "model.expiry_reap".to_string(),
                            actor: "system:model-expiry-reaper".to_string(),
                            source_ip: "127.0.0.1".to_string(),
                            target,
                            config_version_before: version_before,
                            config_version_after: version_after,
                            detail: json!({
                                "reaped": reaped,
                                "removed_providers": removed_providers,
                                "grace_hours": grace_hours,
                            }),
                        },
                    );
                }

                tracing::info!(
                    count = reaped.len(),
                    removed_providers = removed_providers.len(),
                    config_version = version_after,
                    "model expiry reaper removed expired models"
                );

                return Ok(ExpiryReapReport {
                    reaped,
                    removed_providers,
                    cas_retries,
                    skipped_reason: None,
                });
            }
            Err(ConfigStoreError::Conflict { .. }) => {
                cas_retries += 1;
                drop(_write_guard);
                tracing::warn!(
                    attempt = attempt + 1,
                    max = MAX_CAS_ATTEMPTS,
                    "model expiry reaper hit ConfigStore CAS conflict; retrying"
                );
                tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
            }
            Err(e) => {
                return Err(format!("failed to save config after expiry reap: {e}"));
            }
        }
    }

    Err(format!(
        "model expiry reaper exhausted {} CAS retry attempts",
        MAX_CAS_ATTEMPTS
    ))
}

fn sync_reap_to_memory(
    state: &Arc<AppState>,
    reaped_pairs: &HashSet<(String, String)>,
    reaped_names: &HashSet<String>,
    remaining_models: &HashSet<String>,
    removed_providers: &[String],
) {
    let mut cfg = state.config.write();

    // Group reaped model names by provider
    let mut by_provider: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (p, m) in reaped_pairs {
        by_provider.entry(p.as_str()).or_default().insert(m.as_str());
    }

    for (prov_name, due_names) in by_provider {
        if let Some(p) = cfg.providers.get_mut(prov_name) {
            p.model_specs
                .retain(|m| !due_names.contains(m.name.as_str()));
            p.models.retain(|m| !due_names.contains(m.as_str()));
            if due_names.contains(p.default_model.as_str()) {
                p.default_model = p
                    .models
                    .first()
                    .cloned()
                    .or_else(|| p.model_specs.first().map(|m| m.name.clone()))
                    .unwrap_or_default();
            }
        }
    }

    for p_name in removed_providers {
        cfg.providers.remove(p_name);
        cfg.provider_retry_policies.remove(p_name);
    }

    for p in cfg.providers.values_mut() {
        for spec in &mut p.model_specs {
            spec.fallbacks
                .retain(|fb| !reaped_names.contains(fb) || remaining_models.contains(fb));
        }
    }

    for aggr in &mut cfg.aggregate_models {
        aggr.chain.retain(|entry| {
            if let Some((prov, model)) = entry.split_once('/') {
                !reaped_pairs.contains(&(prov.trim().to_string(), model.trim().to_string()))
            } else {
                !reaped_names.contains(entry.trim()) || remaining_models.contains(entry.trim())
            }
        });
    }
    cfg.aggregate_models.retain(|a| !a.chain.is_empty());
    drop(cfg);

    // Mirror handle_admin_delete_provider: purge runtime pool/projection state
    for (p, m) in reaped_pairs {
        state.model_liveness.remove_model(p, m);
    }
    for p_name in removed_providers {
        state.pools.write().remove(p_name);
        state.egress_pools.write().remove(p_name);
        state.stream_proj.remove_node(p_name);
        state.connectivity_sampler.remove_provider(p_name);
        state.model_liveness.remove_provider(p_name);
    }
}

/// Spawn the background expiry reaper loop. Respects `state.shutdown_rx` for
/// clean termination and dynamically reads `expiry_reap_interval_mins` each tick.
pub fn spawn_expiry_reaper(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut shutdown = (*state.shutdown_rx).clone();
        loop {
            let interval_mins = state.config.read().model_lifecycle.expiry_reap_interval_mins;
            if interval_mins == 0 {
                // Disabled: poll slowly so hot-reload enabling it can take effect
                let sleep = tokio::time::sleep(Duration::from_secs(300));
                tokio::select! {
                    _ = sleep => continue,
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            return;
                        }
                    }
                }
                continue;
            }

            let wait = Duration::from_secs(interval_mins.saturating_mul(60));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
            }

            if *shutdown.borrow() {
                return;
            }

            if let Err(e) = reap_expired_models_once(&state, Utc::now()).await {
                tracing::warn!(error = %e, "model expiry reaper tick failed");
            }
        }
    })
}
