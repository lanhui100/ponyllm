//! All-model scheduled liveness probing & state tracking (Phase 4).
//!
//! Architecture:
//! - [`ModelLivenessRegistry`] is an in-memory map keyed by `(provider, model)`
//!   and also implements [`ponyllm_core::telemetry::Projection`]: every live
//!   `GatewayEvent::StreamCompleted` automatically marks the model `healthy`
//!   and refreshes `last_live_traffic_at` with zero overhead on request handlers.
//! - [`spawn_liveness_prober`] runs a low-frequency, bounded-concurrency sweep
//!   (default every 6h, max 2 concurrent probes) over all configured non-expired
//!   models, skipping any model that succeeded on live traffic within
//!   `probe_skip_if_active_within_hours` (default 4h).
//! - Manual `POST /api/admin/models/{name}/test` shares [`probe_single_model`]
//!   and writes its result straight back into `ModelLivenessRegistry`.
//! - **Safety invariant**: probing is strictly observability-only — it NEVER
//!   auto-deletes models or mutates `ConfigFile`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use ponyllm_core::telemetry::{EventEnvelope, GatewayEvent, Projection};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use utoipa::ToSchema;

use crate::routes::admin::types::ModelTestView;
use crate::state::AppState;

const PROBER_LOCK_KEY: &str = "ponyllm-model-liveness-prober";
const MAX_ERROR_MSG_CHARS: usize = 256;

/// Liveness classification for a `(provider, model)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelLivenessStatus {
    /// Never probed and no live traffic observed yet.
    #[default]
    Unknown,
    /// Last probe or recent live traffic succeeded.
    Healthy,
    /// Transient failure (e.g. 429 rate-limited, or single timeout/5xx below threshold).
    Degraded,
    /// Model appears inactive/unavailable (hard error like 404/401/402/geo_blocked
    /// or consecutive failures >= `probe_inactive_threshold`). Surfaced prominently
    /// in the Web Console; never triggers auto-deletion.
    Inactive,
}

impl ModelLivenessStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ModelLivenessStatus::Unknown => "unknown",
            ModelLivenessStatus::Healthy => "healthy",
            ModelLivenessStatus::Degraded => "degraded",
            ModelLivenessStatus::Inactive => "inactive",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "healthy" => ModelLivenessStatus::Healthy,
            "degraded" => ModelLivenessStatus::Degraded,
            "inactive" => ModelLivenessStatus::Inactive,
            _ => ModelLivenessStatus::Unknown,
        }
    }
}

/// Snapshot of a model's liveness state exposed via `GET /api/admin/models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
pub struct ModelLivenessView {
    pub status: ModelLivenessStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_live_traffic_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ok_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_message: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
}

/// Summary of a single scheduled liveness sweep pass.
#[derive(Debug, Clone, Default)]
pub struct LivenessSweepReport {
    pub probed: usize,
    pub skipped_live_traffic: usize,
    pub skipped_expired: usize,
    pub healthy: usize,
    pub degraded: usize,
    pub inactive: usize,
    pub skipped_reason: Option<&'static str>,
}

fn sanitize_err_msg(msg: &str) -> String {
    msg.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(MAX_ERROR_MSG_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

fn format_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Returns true when a probe failure represents a definitive/hard unavailability
/// that should immediately mark the model `inactive` without waiting for retries.
fn is_hard_inactive_failure(result: &ModelTestView) -> bool {
    if matches!(result.http_status, Some(401 | 402 | 403 | 404 | 410)) {
        return true;
    }
    matches!(
        result.error_code.as_deref(),
        Some(
            "unauthorized"
                | "model_not_found"
                | "geo_blocked"
                | "no_credentials"
                | "invalid_credential"
        )
    )
}

/// Thread-safe registry storing per-`(provider, model)` liveness status.
#[derive(Debug, Default)]
pub struct ModelLivenessRegistry {
    entries: RwLock<HashMap<(String, String), ModelLivenessView>>,
}

impl ModelLivenessRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, provider: &str, model: &str) -> Option<ModelLivenessView> {
        self.entries
            .read()
            .get(&(provider.to_string(), model.to_string()))
            .cloned()
    }

    pub fn snapshot_all(&self) -> HashMap<(String, String), ModelLivenessView> {
        self.entries.read().clone()
    }

    pub fn remove_model(&self, provider: &str, model: &str) {
        self.entries
            .write()
            .remove(&(provider.to_string(), model.to_string()));
    }

    pub fn remove_provider(&self, provider: &str) {
        self.entries.write().retain(|(p, _), _| p != provider);
    }

    /// Record a successful live data-plane request for `(provider, model)`.
    pub fn record_live_traffic(&self, provider: &str, model: &str, now: DateTime<Utc>) {
        if provider.is_empty() || model.is_empty() {
            return;
        }
        let ts = format_utc(now);
        let mut map = self.entries.write();
        let entry = map
            .entry((provider.to_string(), model.to_string()))
            .or_default();
        entry.status = ModelLivenessStatus::Healthy;
        entry.last_live_traffic_at = Some(ts.clone());
        entry.last_ok_at = Some(ts);
        entry.consecutive_failures = 0;
        entry.last_error_code = None;
        entry.last_error_message = None;
    }

    /// Returns true if the model succeeded on live traffic within `skip_hours`.
    pub fn should_skip_probe(
        &self,
        provider: &str,
        model: &str,
        skip_hours: u64,
        now: DateTime<Utc>,
    ) -> bool {
        if skip_hours == 0 {
            return false;
        }
        let map = self.entries.read();
        let Some(entry) = map.get(&(provider.to_string(), model.to_string())) else {
            return false;
        };
        let Some(ref raw_ts) = entry.last_live_traffic_at else {
            return false;
        };
        let Ok(last_live) = ponyllm_config::parse_expires_at(raw_ts) else {
            return false;
        };
        let window = chrono::Duration::hours(skip_hours.min(24 * 365) as i64);
        now < last_live + window
    }

    /// Apply a probe result (`ModelTestView`) to the state machine and return
    /// the updated [`ModelLivenessView`].
    pub fn record_probe_result(
        &self,
        provider: &str,
        model: &str,
        result: &ModelTestView,
        inactive_threshold: u32,
        now: DateTime<Utc>,
    ) -> ModelLivenessView {
        let ts = format_utc(now);
        let threshold = inactive_threshold.max(1);
        let mut map = self.entries.write();
        let entry = map
            .entry((provider.to_string(), model.to_string()))
            .or_default();

        entry.last_probed_at = Some(ts.clone());
        entry.last_latency_ms = Some(result.latency_ms);
        entry.last_http_status = result.http_status;

        if result.success {
            entry.status = ModelLivenessStatus::Healthy;
            entry.last_ok_at = Some(ts);
            entry.consecutive_failures = 0;
            entry.last_error_code = None;
            entry.last_error_message = None;
        } else if result.error_code.as_deref() == Some("rate_limited")
            || result.http_status == Some(429)
        {
            // Rate limit / quota exhaustion is transient: mark degraded, never inactive
            entry.status = ModelLivenessStatus::Degraded;
            entry.last_error_code = result
                .error_code
                .clone()
                .or_else(|| Some("rate_limited".to_string()));
            entry.last_error_message = Some(sanitize_err_msg(&result.message));
        } else {
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_error_code = result
                .error_code
                .clone()
                .or_else(|| Some("probe_failed".to_string()));
            entry.last_error_message = Some(sanitize_err_msg(&result.message));

            if is_hard_inactive_failure(result) || entry.consecutive_failures >= threshold {
                entry.status = ModelLivenessStatus::Inactive;
            } else {
                entry.status = ModelLivenessStatus::Degraded;
            }
        }

        entry.clone()
    }

    /// Insert a hydrated record (e.g. from PostgreSQL on startup) without
    /// overwriting fresher in-memory state.
    pub fn merge_hydrated(&self, provider: String, model: String, view: ModelLivenessView) {
        let mut map = self.entries.write();
        map.entry((provider, model)).or_insert(view);
    }
}

impl Projection for ModelLivenessRegistry {
    fn apply(&self, env: &EventEnvelope) {
        if let GatewayEvent::StreamCompleted { .. } = &env.event {
            if let (Some(prov), Some(model)) = (env.provider.as_deref(), env.model.as_deref()) {
                if !prov.is_empty() && !model.is_empty() {
                    self.record_live_traffic(prov, model, Utc::now());
                }
            }
        }
    }
}

/// Check whether `(provider, model)` is still configured in live `AppState`
/// so an in-flight probe completing after a concurrent delete cannot resurrect
/// a ghost liveness entry in memory or PostgreSQL.
pub fn model_still_configured(state: &Arc<AppState>, provider: &str, model: &str) -> bool {
    let cfg = state.config.read();
    cfg.providers.get(provider).is_some_and(|p| {
        p.models.iter().any(|m| m == model) || p.model_specs.iter().any(|s| s.name == model)
    })
}

async fn upsert_liveness_row_on_client(
    client: &tokio_postgres::Client,
    provider: &str,
    model: &str,
    view: &ModelLivenessView,
) {
    let last_probed_at: Option<&str> = view.last_probed_at.as_deref();
    let last_live_at: Option<&str> = view.last_live_traffic_at.as_deref();
    let last_ok_at: Option<&str> = view.last_ok_at.as_deref();
    let latency_ms = view.last_latency_ms.map(|v| v as i64);
    let http_status = view.last_http_status.map(|v| v as i32);
    let status_str = view.status.as_str();
    let consecutive = view.consecutive_failures as i32;

    match tokio::time::timeout(
        Duration::from_secs(3),
        client.execute(
            "INSERT INTO model_liveness_status \
             (provider, model, status, last_probed_at, last_live_traffic_at, last_ok_at, \
              last_latency_ms, last_http_status, last_error_code, last_error_message, \
              consecutive_failures, updated_at) \
             VALUES ($1, $2, $3, $4::text::timestamptz, $5::text::timestamptz, $6::text::timestamptz, $7, $8, $9, $10, $11, NOW()) \
             ON CONFLICT (provider, model) DO UPDATE SET \
               status = EXCLUDED.status, \
               last_probed_at = COALESCE(EXCLUDED.last_probed_at, model_liveness_status.last_probed_at), \
               last_live_traffic_at = COALESCE(EXCLUDED.last_live_traffic_at, model_liveness_status.last_live_traffic_at), \
               last_ok_at = COALESCE(EXCLUDED.last_ok_at, model_liveness_status.last_ok_at), \
               last_latency_ms = EXCLUDED.last_latency_ms, \
               last_http_status = EXCLUDED.last_http_status, \
               last_error_code = EXCLUDED.last_error_code, \
               last_error_message = EXCLUDED.last_error_message, \
               consecutive_failures = EXCLUDED.consecutive_failures, \
               updated_at = NOW()",
            &[
                &provider,
                &model,
                &status_str,
                &last_probed_at,
                &last_live_at,
                &last_ok_at,
                &latency_ms,
                &http_status,
                &view.last_error_code,
                &view.last_error_message,
                &consecutive,
            ],
        ),
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::debug!(provider = %provider, model = %model, error = %e, "model liveness PG upsert failed");
        }
        Err(_) => {
            tracing::debug!(provider = %provider, model = %model, "model liveness PG upsert timed out");
        }
    }
}

/// Best-effort upsert of a single liveness row into PostgreSQL when
/// `PONYLLM_LOCK_DATABASE_URL` is configured. Never fails or blocks the caller.
pub async fn persist_liveness_to_pg(provider: &str, model: &str, view: &ModelLivenessView) {
    let Some((dsn, sslmode)) = crate::pg_conn::lock_db_env() else {
        return;
    };
    let client = match crate::pg_conn::connect_lock_db(&dsn, &sslmode, "model liveness upsert").await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(provider = %provider, model = %model, error = %e, "model liveness PG connect failed");
            return;
        }
    };
    upsert_liveness_row_on_client(&client, provider, model, view).await;
}

/// Best-effort batch upsert of multiple liveness rows over a single PostgreSQL
/// connection (used at the end of a scheduled liveness sweep to avoid opening
/// N connections for N models).
pub async fn persist_liveness_batch_to_pg(rows: &[(String, String, ModelLivenessView)]) {
    if rows.is_empty() {
        return;
    }
    let Some((dsn, sslmode)) = crate::pg_conn::lock_db_env() else {
        return;
    };
    let client = match crate::pg_conn::connect_lock_db(&dsn, &sslmode, "model liveness batch upsert").await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(rows = rows.len(), error = %e, "model liveness batch PG connect failed");
            return;
        }
    };
    for (provider, model, view) in rows {
        upsert_liveness_row_on_client(&client, provider, model, view).await;
    }
}

/// Best-effort hydration of persisted liveness rows from PostgreSQL on startup.
pub async fn hydrate_liveness_from_pg(registry: &ModelLivenessRegistry) {
    let Some((dsn, sslmode)) = crate::pg_conn::lock_db_env() else {
        return;
    };
    let Ok(client) =
        crate::pg_conn::connect_lock_db(&dsn, &sslmode, "model liveness hydrate").await
    else {
        return;
    };
    let Ok(Ok(rows)) = tokio::time::timeout(
        Duration::from_secs(5),
        client.query(
            r#"SELECT provider, model, status,
                    to_char(last_probed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"'),
                    to_char(last_live_traffic_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"'),
                    to_char(last_ok_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"'),
                    last_latency_ms, last_http_status, last_error_code, last_error_message,
                    consecutive_failures
             FROM model_liveness_status"#,
            &[],
        ),
    )
    .await
    else {
        return;
    };

    for row in rows {
        let provider: String = row.get(0);
        let model: String = row.get(1);
        let status_str: String = row.get(2);
        let last_probed: Option<String> = row.get(3);
        let last_live: Option<String> = row.get(4);
        let last_ok: Option<String> = row.get(5);
        let latency: Option<i64> = row.get(6);
        let http_status: Option<i32> = row.get(7);
        let err_code: Option<String> = row.get(8);
        let err_msg: Option<String> = row.get(9);
        let consecutive: i32 = row.get(10);

        registry.merge_hydrated(
            provider,
            model,
            ModelLivenessView {
                status: ModelLivenessStatus::from_db_str(&status_str),
                last_probed_at: last_probed,
                last_live_traffic_at: last_live,
                last_ok_at: last_ok,
                last_latency_ms: latency.and_then(|v| u64::try_from(v).ok()),
                last_http_status: http_status.and_then(|v| u16::try_from(v).ok()),
                last_error_code: err_code,
                last_error_message: err_msg,
                consecutive_failures: u32::try_from(consecutive).unwrap_or(0),
            },
        );
    }
}

struct PgProberLockGuard {
    client: tokio_postgres::Client,
}

impl PgProberLockGuard {
    async fn try_acquire() -> Option<Result<Self, ()>> {
        let (dsn, sslmode) = crate::pg_conn::lock_db_env()?;
        let client = match crate::pg_conn::connect_lock_db(&dsn, &sslmode, "liveness prober").await
        {
            Ok(c) => c,
            Err(_) => return None,
        };
        let row = match tokio::time::timeout(
            Duration::from_secs(5),
            client.query_one(
                "SELECT pg_try_advisory_lock(hashtext($1))",
                &[&PROBER_LOCK_KEY],
            ),
        )
        .await
        {
            Ok(Ok(r)) => r,
            _ => return None,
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
                &[&PROBER_LOCK_KEY],
            ),
        )
        .await;
    }
}

/// Execute a single scheduled liveness sweep across all configured models.
/// Never deletes models or mutates `ConfigFile`.
pub async fn run_liveness_probe_sweep_once(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
) -> LivenessSweepReport {
    if *state.shutdown_rx.borrow() {
        return LivenessSweepReport {
            skipped_reason: Some("draining"),
            ..Default::default()
        };
    }

    let lifecycle = state.config.read().model_lifecycle.clone();
    if !lifecycle.probe_enabled || lifecycle.probe_interval_hours == 0 {
        return LivenessSweepReport {
            skipped_reason: Some("probe_disabled"),
            ..Default::default()
        };
    }

    // Build provider snapshot (prefer ConfigStore for full ProviderSection + keys;
    // fall back to in-memory GatewayConfig + KeyPools when ConfigStore is absent).
    let providers_snapshot: HashMap<String, ponyllm_config::ProviderSection> =
        if let Some(ref store) = state.config_store {
            match store.load().await {
                Ok((file, _)) => file.providers,
                Err(e) => {
                    tracing::warn!(error = %e, "liveness prober failed to load ConfigStore; falling back to in-memory config");
                    build_provider_sections_from_memory(state)
                }
            }
        } else {
            build_provider_sections_from_memory(state)
        };

    let mut targets: Vec<(String, ponyllm_config::ProviderSection, String)> = Vec::new();
    let mut report = LivenessSweepReport::default();

    let mut prov_names: Vec<String> = providers_snapshot.keys().cloned().collect();
    prov_names.sort();

    for prov_name in prov_names {
        let Some(p_sec) = providers_snapshot.get(&prov_name) else {
            continue;
        };
        let mut model_names: Vec<String> = Vec::new();
        for m in &p_sec.model_configs {
            if !model_names.contains(&m.name) {
                model_names.push(m.name.clone());
            }
        }
        for m in &p_sec.models {
            if !model_names.contains(m) {
                model_names.push(m.clone());
            }
        }
        model_names.sort();

        for model_name in model_names {
            let m_cfg = p_sec.get_model_config(&model_name);
            if ponyllm_config::is_expires_at_expired(m_cfg.expires_at.as_deref(), now) {
                report.skipped_expired += 1;
                continue;
            }
            if state.model_liveness.should_skip_probe(
                &prov_name,
                &model_name,
                lifecycle.probe_skip_if_active_within_hours,
                now,
            ) {
                report.skipped_live_traffic += 1;
                continue;
            }
            targets.push((prov_name.clone(), p_sec.clone(), model_name));
        }
    }

    if targets.is_empty() {
        return report;
    }

    let max_conc = lifecycle.probe_max_concurrency.clamp(1, 8);
    let sem = Arc::new(Semaphore::new(max_conc));
    let threshold = lifecycle.probe_inactive_threshold;

    let mut handles = Vec::with_capacity(targets.len());
    for (prov_name, p_sec, model_name) in targets {
        let state_cl = state.clone();
        let sem_cl = sem.clone();
        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem_cl.acquire_owned().await else {
                return None;
            };
            if *state_cl.shutdown_rx.borrow() {
                return None;
            }
            let test_view = crate::routes::admin::models::probe_single_model(
                &state_cl,
                &prov_name,
                &p_sec,
                &model_name,
            )
            .await;
            if !model_still_configured(&state_cl, &prov_name, &model_name) {
                return None;
            }
            let updated = state_cl.model_liveness.record_probe_result(
                &prov_name,
                &model_name,
                &test_view,
                threshold,
                Utc::now(),
            );
            Some((prov_name, model_name, updated))
        }));
    }

    let mut pg_batch: Vec<(String, String, ModelLivenessView)> = Vec::new();
    for h in handles {
        if let Ok(Some((prov_name, model_name, updated))) = h.await {
            report.probed += 1;
            match updated.status {
                ModelLivenessStatus::Healthy => report.healthy += 1,
                ModelLivenessStatus::Degraded => report.degraded += 1,
                ModelLivenessStatus::Inactive => report.inactive += 1,
                ModelLivenessStatus::Unknown => {}
            }
            pg_batch.push((prov_name, model_name, updated));
        }
    }
    persist_liveness_batch_to_pg(&pg_batch).await;

    tracing::info!(
        probed = report.probed,
        healthy = report.healthy,
        degraded = report.degraded,
        inactive = report.inactive,
        skipped_live_traffic = report.skipped_live_traffic,
        skipped_expired = report.skipped_expired,
        "scheduled model liveness sweep completed"
    );

    report
}

fn build_provider_sections_from_memory(
    state: &Arc<AppState>,
) -> HashMap<String, ponyllm_config::ProviderSection> {
    let cfg = state.config.read();
    let pools = state.pools.read();
    let mut out = HashMap::new();
    for (p_name, p_cfg) in &cfg.providers {
        let keys = pools
            .get(p_name)
            .map(|pool| {
                pool.snapshot_keys()
                    .into_iter()
                    .map(|k| ponyllm_config::KeySection::new(&k.id, &k.api_key, k.priority, k.weight))
                    .collect()
            })
            .unwrap_or_default();
        let model_configs = p_cfg
            .model_specs
            .iter()
            .map(|ms| ponyllm_config::ModelConfig {
                name: ms.name.clone(),
                tier: ms.tier,
                protocol: ms.protocol,
                base_url: ms.base_url.clone(),
                proxy: ms.proxy.clone(),
                expires_at: ms.expires_at.clone(),
                lifecycle_note: ms.lifecycle_note.clone(),
                ..Default::default()
            })
            .collect();
        out.insert(
            p_name.clone(),
            ponyllm_config::ProviderSection {
                base_url: p_cfg.base_url.clone(),
                default_model: p_cfg.default_model.clone(),
                models: p_cfg.models.clone(),
                model_configs,
                keys,
                default_protocol: p_cfg.default_protocol,
                chat_url: p_cfg.chat_url.clone(),
                responses_url: p_cfg.responses_url.clone(),
                messages_url: p_cfg.messages_url.clone(),
                proxy: p_cfg.proxy.clone(),
                ..Default::default()
            },
        );
    }
    out
}

/// Spawn the background scheduled liveness prober loop.
pub fn spawn_liveness_prober(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut shutdown = (*state.shutdown_rx).clone();

        // Hydrate any persisted liveness rows from PG on startup
        hydrate_liveness_from_pg(&state.model_liveness).await;

        // Short staggered initial delay (120s) so boot traffic is never disturbed
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(120)) => {}
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    return;
                }
            }
        }

        loop {
            if *shutdown.borrow() {
                return;
            }

            let lifecycle = state.config.read().model_lifecycle.clone();
            if lifecycle.probe_enabled && lifecycle.probe_interval_hours > 0 {
                match PgProberLockGuard::try_acquire().await {
                    Some(Ok(guard)) => {
                        let _ = run_liveness_probe_sweep_once(&state, Utc::now()).await;
                        guard.release().await;
                    }
                    Some(Err(())) => {
                        tracing::debug!("liveness prober lock held by peer replica; skipping tick");
                    }
                    None => {
                        let _ = run_liveness_probe_sweep_once(&state, Utc::now()).await;
                    }
                }
            }

            let hours = state
                .config
                .read()
                .model_lifecycle
                .probe_interval_hours
                .clamp(1, 24 * 7);
            let wait = Duration::from_secs(hours.saturating_mul(3600));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    })
}

impl AppState {
    /// Probe-only variant of `http_client_for_provider`: resolves the same
    /// effective proxy, but never follows redirects.
    pub fn probe_http_client_for_provider(&self, provider_name: &str) -> reqwest::Client {
        self.probe_http_client_for_model(provider_name, "")
    }

    /// Model-aware probe HTTP client: inherits model-level `proxy` override >
    /// provider `proxy` > gateway `proxy`, while never following redirects.
    pub fn probe_http_client_for_model(
        &self,
        provider_name: &str,
        model_name: &str,
    ) -> reqwest::Client {
        let proxy_url = {
            let cfg = self.config.read();
            match cfg
                .providers
                .get(provider_name)
                .map(|p| p.effective_proxy_for_model(model_name))
                .unwrap_or(crate::config::EffectiveProxy::InheritGateway)
            {
                crate::config::EffectiveProxy::Custom(url) => Some(url.to_string()),
                crate::config::EffectiveProxy::Direct => Some(String::new()),
                crate::config::EffectiveProxy::InheritGateway => cfg.proxy.clone(),
            }
        };
        let proxy_opt = proxy_url.as_deref().filter(|s| !s.is_empty());
        ponyllm_core::executor::create_probe_http_client_with_options(proxy_opt)
    }
}

pub(crate) fn is_target_expired(
    config: &crate::config::GatewayConfig,
    provider_name: &str,
    model_name: &str,
    now_utc: DateTime<Utc>,
) -> bool {
    config
        .providers
        .get(provider_name)
        .is_some_and(|p| p.get_model_spec(model_name).is_expired_at(now_utc))
}

pub(crate) fn is_aggregate_all_expired(
    config: &crate::config::GatewayConfig,
    chain: &[String],
    now_utc: DateTime<Utc>,
) -> bool {
    if chain.is_empty() {
        return false;
    }
    !chain.iter().any(|entry| {
        if let Some((prov, model)) = entry.split_once('/') {
            config
                .providers
                .get(prov.trim())
                .map(|p| !p.get_model_spec(model.trim()).is_expired_at(now_utc))
                .unwrap_or(false)
        } else {
            config.providers.values().any(|p| {
                p.models.iter().any(|m| m == entry.trim())
                    && !p.get_model_spec(entry.trim()).is_expired_at(now_utc)
            })
        }
    })
}
