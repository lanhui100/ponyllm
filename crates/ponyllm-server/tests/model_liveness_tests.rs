use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use chrono::{Duration, Utc};
use ponyllm_config::{ConfigFile, KeySection, ModelConfig, ModelLifecycleConfig, ProviderSection};
use ponyllm_core::pool::{ApiKeyEntry, KeyPool, ModelTier, RoutingStrategy};
use ponyllm_core::telemetry::{
    EventEnvelope, GatewayEvent, Projection, StageTimings, StreamFlowSample,
};
use ponyllm_server::admin_store::{ConfigStore, FileConfigStore};
use ponyllm_server::model_liveness::{
    run_liveness_probe_sweep_once, ModelLivenessRegistry, ModelLivenessStatus,
};
use ponyllm_server::routes::admin::ModelTestView;
use ponyllm_server::{create_app, AppState, GatewayConfig, ModelSpec, ProviderConfig};
use reqwest::StatusCode;

#[test]
fn liveness_state_machine_transitions_and_live_traffic_skip() {
    let reg = ModelLivenessRegistry::new();
    let t0 = Utc::now();

    // 1. 429 rate_limited -> Degraded, never Inactive even repeated
    let rl = ModelTestView {
        success: false,
        latency_ms: 120,
        http_status: Some(429),
        error_code: Some("rate_limited".to_string()),
        message: "too many requests".to_string(),
    };
    let v1 = reg.record_probe_result("p", "m-rl", &rl, 2, t0);
    assert_eq!(v1.status, ModelLivenessStatus::Degraded);
    let v2 = reg.record_probe_result("p", "m-rl", &rl, 2, t0 + Duration::minutes(5));
    assert_eq!(v2.status, ModelLivenessStatus::Degraded);
    assert_eq!(v2.consecutive_failures, 0);

    // 2. Transient timeout: 1st -> Degraded, 2nd (>= threshold 2) -> Inactive
    let timeout = ModelTestView {
        success: false,
        latency_ms: 3000,
        http_status: None,
        error_code: Some("timeout".to_string()),
        message: "timed out".to_string(),
    };
    let t1 = reg.record_probe_result("p", "m-flaky", &timeout, 2, t0);
    assert_eq!(t1.status, ModelLivenessStatus::Degraded);
    assert_eq!(t1.consecutive_failures, 1);
    let t2 = reg.record_probe_result("p", "m-flaky", &timeout, 2, t0 + Duration::hours(6));
    assert_eq!(t2.status, ModelLivenessStatus::Inactive);
    assert_eq!(t2.consecutive_failures, 2);

    // 3. Hard error (404) -> immediately Inactive on 1st failure
    let not_found = ModelTestView {
        success: false,
        latency_ms: 80,
        http_status: Some(404),
        error_code: Some("upstream_error".to_string()),
        message: "upstream returned HTTP 404".to_string(),
    };
    let nf = reg.record_probe_result("p", "m-dead", &not_found, 2, t0);
    assert_eq!(nf.status, ModelLivenessStatus::Inactive);

    // 4. Live traffic via Projection::apply(StreamCompleted) recovers Inactive -> Healthy
    let env = EventEnvelope {
        seq: 1,
        wall_ms: t0.timestamp_millis() as u64,
        elapsed_ms: 10.0,
        session_id: None,
        endpoint: "/v1/chat/completions".to_string(),
        request_id: "req-1".to_string(),
        provider: Some("p".to_string()),
        model: Some("m-dead".to_string()),
        event: GatewayEvent::StreamCompleted {
            key_id: Some("k1".to_string()),
            flow: StreamFlowSample::default(),
            stages: StageTimings::default(),
            request_snippet: None,
            response_snippet: None,
        },
    };
    reg.apply(&env);
    let recovered = reg.get("p", "m-dead").unwrap();
    assert_eq!(recovered.status, ModelLivenessStatus::Healthy);
    assert_eq!(recovered.consecutive_failures, 0);
    assert!(recovered.last_live_traffic_at.is_some());

    // 5. should_skip_probe window
    let now = Utc::now();
    assert!(reg.should_skip_probe("p", "m-dead", 4, now));
    assert!(!reg.should_skip_probe("p", "m-dead", 4, now + Duration::hours(5)));
    assert!(!reg.should_skip_probe("p", "m-dead", 0, now));
}

#[tokio::test]
async fn scheduled_sweep_probes_models_skips_active_and_expired_and_never_deletes() {
    std::env::set_var("PONYLLM_ALLOW_LOOPBACK_PROBE", "1");

    let busy_hits = Arc::new(AtomicUsize::new(0));
    let busy_hits_cl = busy_hits.clone();

    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let busy_hits = busy_hits_cl.clone();
            async move {
                let model = body["model"].as_str().unwrap_or("");
                match model {
                    "ok-model" => (
                        StatusCode::OK,
                        Json(serde_json::json!({"id": "chatcmpl-1", "choices": []})),
                    ),
                    "dead-model" => (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({"error": {"message": "model not found"}})),
                    ),
                    "busy-model" => {
                        busy_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({"id": "chatcmpl-2", "choices": []})),
                        )
                    }
                    _ => (
                        StatusCode::OK,
                        Json(serde_json::json!({"id": "chatcmpl-x", "choices": []})),
                    ),
                }
            }
        }),
    );

    let up_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(up_listener, mock_upstream).await.unwrap();
    });

    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let api_key = "admin-liveness-token".to_string();
    let now = Utc::now();
    let expired_ts = (now - Duration::hours(1)).to_rfc3339();

    let mut file = ConfigFile::default();
    file.gateway.api_key = api_key.clone();
    file.gateway.web_enabled = true;
    file.gateway.admin_write_enabled = true;
    file.model_lifecycle = ModelLifecycleConfig {
        probe_enabled: true,
        probe_interval_hours: 6,
        probe_skip_if_active_within_hours: 4,
        probe_max_concurrency: 2,
        probe_inactive_threshold: 2,
        ..Default::default()
    };
    file.providers.insert(
        "mock-prov".to_string(),
        ProviderSection {
            base_url: format!("http://{up_addr}/v1"),
            default_model: "ok-model".to_string(),
            models: vec![
                "ok-model".to_string(),
                "dead-model".to_string(),
                "busy-model".to_string(),
                "expired-model".to_string(),
            ],
            model_configs: vec![
                ModelConfig {
                    name: "ok-model".to_string(),
                    tier: ModelTier::Standard,
                    ..Default::default()
                },
                ModelConfig {
                    name: "dead-model".to_string(),
                    tier: ModelTier::Standard,
                    ..Default::default()
                },
                ModelConfig {
                    name: "busy-model".to_string(),
                    tier: ModelTier::Standard,
                    ..Default::default()
                },
                ModelConfig {
                    name: "expired-model".to_string(),
                    tier: ModelTier::Standard,
                    expires_at: Some(expired_ts.clone()),
                    ..Default::default()
                },
            ],
            keys: vec![KeySection::new("k1", "sk-mock", 1, 10)],
            ..Default::default()
        },
    );
    file.save_to_path(config_path.to_str().unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.api_key = api_key.clone();
    gw.web_enabled = true;
    gw.admin_write_enabled = true;
    gw.model_lifecycle = file.model_lifecycle.clone();
    gw.providers.insert(
        "mock-prov".to_string(),
        ProviderConfig {
            base_url: format!("http://{up_addr}/v1"),
            default_model: "ok-model".to_string(),
            models: vec![
                "ok-model".to_string(),
                "dead-model".to_string(),
                "busy-model".to_string(),
                "expired-model".to_string(),
            ],
            model_specs: vec![
                ModelSpec {
                    name: "ok-model".to_string(),
                    ..Default::default()
                },
                ModelSpec {
                    name: "dead-model".to_string(),
                    ..Default::default()
                },
                ModelSpec {
                    name: "busy-model".to_string(),
                    ..Default::default()
                },
                ModelSpec {
                    name: "expired-model".to_string(),
                    expires_at: Some(expired_ts),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );

    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw).with_config_store(store.clone()));
    let pool = Arc::new(KeyPool::new("mock-prov", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-mock", 1, 10));
    state.register_pool("mock-prov", pool);

    // Mark busy-model as having recent live traffic
    state
        .model_liveness
        .record_live_traffic("mock-prov", "busy-model", now - Duration::minutes(10));

    let report = run_liveness_probe_sweep_once(&state, now).await;
    assert!(report.skipped_reason.is_none());
    assert_eq!(report.probed, 2);
    assert_eq!(report.healthy, 1);
    assert_eq!(report.inactive, 1);
    assert_eq!(report.skipped_live_traffic, 1);
    assert_eq!(report.skipped_expired, 1);
    assert_eq!(
        busy_hits.load(Ordering::SeqCst),
        0,
        "recently active model must not be probed"
    );

    // CRITICAL INVARIANT: dead-model is marked inactive but NEVER deleted from config
    let (disk_cfg, _) = store.load().await.unwrap();
    assert!(
        disk_cfg.providers["mock-prov"]
            .models
            .contains(&"dead-model".to_string()),
        "liveness probing must never auto-delete models"
    );

    // Verify GET /api/admin/models exposes liveness field accurately
    let app = create_app(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/api/admin/models"))
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let models: Vec<serde_json::Value> = resp.json().await.unwrap();
    let dead = models
        .iter()
        .find(|m| m["name"] == "dead-model")
        .expect("dead-model present");
    assert_eq!(dead["liveness"]["status"], "inactive");
    assert_eq!(dead["liveness"]["last_http_status"], 404);

    let ok = models
        .iter()
        .find(|m| m["name"] == "ok-model")
        .expect("ok-model present");
    assert_eq!(ok["liveness"]["status"], "healthy");
    assert_eq!(ok["liveness"]["last_http_status"], 200);
}

#[tokio::test]
async fn manual_test_writeback_delete_purge_and_probe_disabled() {
    std::env::set_var("PONYLLM_ALLOW_LOOPBACK_PROBE", "1");

    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| async move {
            let model = body["model"].as_str().unwrap_or("");
            if model == "fail-model" {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": {"message": "not found"}})),
                )
            } else {
                (
                    StatusCode::OK,
                    Json(serde_json::json!({"id": "chatcmpl-manual", "choices": []})),
                )
            }
        }),
    );

    let up_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(up_listener, mock_upstream).await.unwrap();
    });

    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let api_key = "admin-manual-liveness-token".to_string();

    let mut file = ConfigFile::default();
    file.gateway.api_key = api_key.clone();
    file.gateway.web_enabled = true;
    file.gateway.admin_write_enabled = true;
    file.model_lifecycle = ModelLifecycleConfig {
        probe_enabled: false,
        ..Default::default()
    };
    file.providers.insert(
        "manual-prov".to_string(),
        ProviderSection {
            base_url: format!("http://{up_addr}/v1"),
            default_model: "pass-model".to_string(),
            models: vec!["pass-model".to_string(), "fail-model".to_string()],
            model_configs: vec![
                ModelConfig {
                    name: "pass-model".to_string(),
                    tier: ModelTier::Standard,
                    ..Default::default()
                },
                ModelConfig {
                    name: "fail-model".to_string(),
                    tier: ModelTier::Standard,
                    ..Default::default()
                },
            ],
            keys: vec![KeySection::new("k1", "sk-mock", 1, 10)],
            ..Default::default()
        },
    );
    file.save_to_path(config_path.to_str().unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.api_key = api_key.clone();
    gw.web_enabled = true;
    gw.admin_write_enabled = true;
    gw.model_lifecycle = file.model_lifecycle.clone();
    gw.providers.insert(
        "manual-prov".to_string(),
        ProviderConfig {
            base_url: format!("http://{up_addr}/v1"),
            default_model: "pass-model".to_string(),
            models: vec!["pass-model".to_string(), "fail-model".to_string()],
            model_specs: vec![
                ModelSpec {
                    name: "pass-model".to_string(),
                    ..Default::default()
                },
                ModelSpec {
                    name: "fail-model".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );

    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw).with_config_store(store));
    let pool = Arc::new(KeyPool::new("manual-prov", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-mock", 1, 10));
    state.register_pool("manual-prov", pool);

    // 1. probe_enabled = false skips scheduled sweep completely
    let skip_report = run_liveness_probe_sweep_once(&state, Utc::now()).await;
    assert_eq!(skip_report.skipped_reason, Some("probe_disabled"));
    assert_eq!(skip_report.probed, 0);

    let app = create_app(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 2. Manual POST /api/admin/models/fail-model/test writes back inactive liveness
    let resp = client
        .post(format!("http://{addr}/api/admin/models/fail-model/test"))
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&serde_json::json!({"provider": "manual-prov"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["success"], false);
    assert_eq!(body["http_status"], 404);

    let liveness = state
        .model_liveness
        .get("manual-prov", "fail-model")
        .expect("manual test must write back liveness");
    assert_eq!(liveness.status, ModelLivenessStatus::Inactive);

    // 3. DELETE /api/admin/models/fail-model purges liveness and prevents ghost resurrection
    assert!(ponyllm_server::model_liveness::model_still_configured(
        &state,
        "manual-prov",
        "fail-model"
    ));
    let list_resp = client
        .get(format!("http://{addr}/api/admin/models"))
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .unwrap();
    let etag = list_resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("\"0\"")
        .to_string();
    let del = client
        .delete(format!(
            "http://{addr}/api/admin/models/fail-model?provider=manual-prov"
        ))
        .header("Authorization", format!("Bearer {api_key}"))
        .header("If-Match", etag)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::OK);
    assert!(
        state.model_liveness.get("manual-prov", "fail-model").is_none(),
        "deleting model must purge its liveness entry"
    );
    assert!(
        !ponyllm_server::model_liveness::model_still_configured(
            &state,
            "manual-prov",
            "fail-model"
        ),
        "deleted model must not pass model_still_configured check"
    );
}
