use chrono::{Duration, Utc};
use ponyllm_config::{
    is_expires_at_expired, normalize_expires_at, parse_expires_at, ConfigFile, KeySection,
    ModelConfig, ModelLifecycleConfig, ProviderSection,
};
use ponyllm_core::pool::{ApiKeyEntry, BillingMode, KeyPool, ModelTier, RoutingStrategy};
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::routes::models::ParsedRequestModel;
use ponyllm_server::{create_app, AppState, GatewayConfig, ModelSpec, ProviderConfig};
use reqwest::StatusCode;
use std::collections::HashMap;
use std::sync::Arc;

fn build_state_with_models(models: Vec<ModelSpec>) -> Arc<AppState> {
    let mut providers = HashMap::new();
    let names: Vec<String> = models.iter().map(|m| m.name.clone()).collect();
    providers.insert(
        "free-prov".to_string(),
        ProviderConfig {
            base_url: "https://api.example.com/v1".to_string(),
            default_model: names.first().cloned().unwrap_or_default(),
            models: names,
            model_specs: models,
            ..Default::default()
        },
    );
    let gw = GatewayConfig {
        providers,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(gw));
    let pool = Arc::new(KeyPool::new("free-prov", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-test-key", 1, 10));
    state.register_pool("free-prov", pool);
    state
}

#[test]
fn config_expires_at_helpers_validate_and_normalize() {
    let norm = normalize_expires_at("2099-01-01T08:00:00+08:00").expect("valid rfc3339");
    assert_eq!(norm, "2099-01-01T00:00:00Z");
    assert!(parse_expires_at("not-a-date").is_err());
    assert!(parse_expires_at("").is_err());

    let now = Utc::now();
    let past = (now - Duration::minutes(5)).to_rfc3339();
    let future = (now + Duration::hours(2)).to_rfc3339();
    assert!(is_expires_at_expired(Some(&past), now));
    assert!(!is_expires_at_expired(Some(&future), now));
    assert!(!is_expires_at_expired(None, now));
    // Malformed legacy string fails open on read path rather than panicking
    assert!(!is_expires_at_expired(Some("corrupt"), now));
}

#[test]
fn lifecycle_config_defaults_match_adr() {
    let cfg = ModelLifecycleConfig::default();
    assert_eq!(cfg.expiry_grace_hours, 24);
    assert_eq!(cfg.expiry_reap_interval_mins, 15);
    assert!(!cfg.cascade_delete_empty_provider);
    assert!(cfg.probe_enabled);
    assert_eq!(cfg.probe_interval_hours, 6);
    assert_eq!(cfg.probe_skip_if_active_within_hours, 4);
    assert_eq!(cfg.probe_max_concurrency, 2);
    assert_eq!(cfg.probe_inactive_threshold, 2);
}

#[test]
fn expired_model_hidden_from_v1_models_and_blocked_from_routing() {
    let now = Utc::now();
    let past = (now - Duration::minutes(1)).to_rfc3339();
    let future = (now + Duration::hours(12)).to_rfc3339();

    let state = build_state_with_models(vec![
        ModelSpec {
            name: "expired-free".to_string(),
            tier: ModelTier::Standard,
            expires_at: Some(past),
            ..Default::default()
        },
        ModelSpec {
            name: "active-free".to_string(),
            tier: ModelTier::Standard,
            expires_at: Some(future),
            ..Default::default()
        },
        ModelSpec {
            name: "permanent-model".to_string(),
            tier: ModelTier::Standard,
            expires_at: None,
            ..Default::default()
        },
    ]);

    // 1. /v1/models listing excludes expired-free
    let listed = state.list_all_models_with_capacity();
    let ids: Vec<&str> = listed.iter().map(|m| m.id.as_str()).collect();
    assert!(
        !ids.iter().any(|id| id.contains("expired-free")),
        "expired model must be excluded from /v1/models, got: {ids:?}"
    );
    assert!(ids.iter().any(|id| id.contains("active-free")));
    assert!(ids.iter().any(|id| id.contains("permanent-model")));

    // 2. Pinned routing to expired-free returns empty candidates
    let parsed_expired = ParsedRequestModel::parse("expired-free");
    let targets_expired = state
        .resolve_routed_targets(&parsed_expired, None)
        .unwrap_or_default();
    assert!(
        targets_expired.is_empty(),
        "expired model must not be routed, got: {targets_expired:?}"
    );

    // 3. Pinned routing to active-free succeeds
    let parsed_active = ParsedRequestModel::parse("active-free");
    let targets_active = state
        .resolve_routed_targets(&parsed_active, None)
        .expect("active model should resolve");
    assert_eq!(targets_active.len(), 1);
    assert_eq!(targets_active[0].physical_model, "active-free");

    // 4. Auto routing excludes expired-free
    let parsed_auto = ParsedRequestModel::parse("auto");
    let targets_auto = state
        .resolve_routed_targets(&parsed_auto, None)
        .expect("auto should resolve non-expired models");
    assert!(
        !targets_auto
            .iter()
            .any(|t| t.physical_model == "expired-free"),
        "auto routing must exclude expired model"
    );
    assert!(targets_auto
        .iter()
        .any(|t| t.physical_model == "active-free"));
}

#[tokio::test]
async fn admin_api_model_expires_at_crud_and_validation() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let api_key = "admin-expiry-token".to_string();

    let raw_keys = vec![KeySection::new("key-1", "sk-test-123456", 1, 10)];
    let provider_sec = ProviderSection {
        base_url: "https://api.example.com/v1".to_string(),
        default_model: "base-model".to_string(),
        strategy: "round_robin".to_string(),
        billing_mode: BillingMode::Metered,
        models: vec!["base-model".to_string()],
        model_configs: vec![ModelConfig {
            name: "base-model".to_string(),
            tier: ModelTier::Standard,
            billing_mode: Some(BillingMode::Metered),
            context_window: "128K".to_string(),
            max_output: "16K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
            ..Default::default()
        }],
        keys: raw_keys.clone(),
        ..Default::default()
    };

    let mut config_file = ConfigFile::default();
    config_file.gateway.api_key = api_key.clone();
    config_file.gateway.web_enabled = true;
    config_file.gateway.admin_write_enabled = true;
    config_file
        .providers
        .insert("prov".to_string(), provider_sec);
    config_file
        .save_to_path(config_path.to_str().unwrap())
        .unwrap();

    let mut gw = GatewayConfig::default();
    gw.api_key = api_key.clone();
    gw.web_enabled = true;
    gw.admin_write_enabled = true;
    gw.providers.insert(
        "prov".to_string(),
        ProviderConfig {
            base_url: "https://api.example.com/v1".to_string(),
            default_model: "base-model".to_string(),
            models: vec!["base-model".to_string()],
            model_specs: vec![ModelSpec {
                name: "base-model".to_string(),
                tier: ModelTier::Standard,
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw).with_config_store(store));
    let pool = Arc::new(KeyPool::new("prov", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("key-1", "sk-test-123456", 1, 10));
    state.register_pool("prov", pool);

    let app = create_app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    let auth = format!("Bearer {api_key}");

    // Helper to fetch current ETag from GET /api/admin/overview
    let fetch_etag = || async {
        let resp = client
            .get(format!("{base}/api/admin/overview"))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        format!("\"{}\"", body["config_version"].as_u64().unwrap())
    };

    // 1. Invalid RFC 3339 -> 400 invalid_expires_at
    let etag = fetch_etag().await;
    let resp = client
        .post(format!("{base}/api/admin/models"))
        .header("Authorization", &auth)
        .header("If-Match", &etag)
        .json(&serde_json::json!({
            "provider": "prov",
            "name": "bad-date-model",
            "expires_at": "2099/01/01"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_expires_at");

    // 2. Past timestamp -> 400 expires_at_in_past
    let past_ts = (Utc::now() - Duration::hours(1)).to_rfc3339();
    let resp = client
        .post(format!("{base}/api/admin/models"))
        .header("Authorization", &auth)
        .header("If-Match", &etag)
        .json(&serde_json::json!({
            "provider": "prov",
            "name": "past-model",
            "expires_at": past_ts
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "expires_at_in_past");

    // 3. Valid future timestamp with timezone offset -> 201 normalized to Z
    let resp = client
        .post(format!("{base}/api/admin/models"))
        .header("Authorization", &auth)
        .header("If-Match", &etag)
        .json(&serde_json::json!({
            "provider": "prov",
            "name": "promo-free",
            "expires_at": "2099-06-15T08:00:00+08:00",
            "lifecycle_note": "summer free promo"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Verify GET /api/admin/models returns normalized expires_at, is_expired=false, lifecycle_note
    let resp = client
        .get(format!("{base}/api/admin/models"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let list_body: serde_json::Value = resp.json().await.unwrap();
    let etag2 = fetch_etag().await;
    let promo = list_body
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "promo-free")
        .expect("promo-free in GET /api/admin/models");
    assert_eq!(promo["expires_at"], "2099-06-15T00:00:00Z");
    assert_eq!(promo["is_expired"], false);
    assert_eq!(promo["lifecycle_note"], "summer free promo");

    // 4. PUT clears expires_at with "never" and clears lifecycle_note with ""
    let resp = client
        .put(format!("{base}/api/admin/models/promo-free"))
        .header("Authorization", &auth)
        .header("If-Match", &etag2)
        .json(&serde_json::json!({
            "expires_at": "never",
            "lifecycle_note": ""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = client
        .get(format!("{base}/api/admin/models"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let list_body: serde_json::Value = resp.json().await.unwrap();
    let promo = list_body
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "promo-free")
        .unwrap();
    assert!(promo["expires_at"].is_null());
    assert_eq!(promo["is_expired"], false);
    assert!(promo["lifecycle_note"].is_null());
}

#[test]
fn expired_model_aliases_and_all_expired_aggregate_hidden_from_v1_models() {
    use ponyllm_config::AggregateModelSpec;
    let past = (Utc::now() - Duration::minutes(10)).to_rfc3339();
    let future = (Utc::now() + Duration::hours(10)).to_rfc3339();

    let mut providers = HashMap::new();
    providers.insert(
        "prov".to_string(),
        ProviderConfig {
            base_url: "https://api.example.com/v1".to_string(),
            default_model: "claude-sonnet-4-6".to_string(),
            models: vec![
                "claude-sonnet-4-6".to_string(),
                "live-fallback".to_string(),
            ],
            model_specs: vec![
                ModelSpec {
                    name: "claude-sonnet-4-6".to_string(),
                    tier: ModelTier::Standard,
                    expires_at: Some(past.clone()),
                    ..Default::default()
                },
                ModelSpec {
                    name: "live-fallback".to_string(),
                    tier: ModelTier::Standard,
                    expires_at: Some(future),
                    fallbacks: vec!["claude-sonnet-4-6".to_string()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let gw = GatewayConfig {
        providers,
        aggregate_models: vec![
            AggregateModelSpec {
                name: "dead-aggr".to_string(),
                chain: vec!["prov/claude-sonnet-4-6".to_string()],
                cooldown_secs: 90,
            },
            AggregateModelSpec {
                name: "live-aggr".to_string(),
                chain: vec![
                    "prov/claude-sonnet-4-6".to_string(),
                    "prov/live-fallback".to_string(),
                ],
                cooldown_secs: 90,
            },
        ],
        ..Default::default()
    };
    let state = Arc::new(AppState::new(gw));
    let pool = Arc::new(KeyPool::new("prov", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-test-key", 1, 10));
    state.register_pool("prov", pool);

    let listed = state.list_all_models_with_capacity();
    let ids: Vec<&str> = listed.iter().map(|m| m.id.as_str()).collect();
    // Neither canonical expired model nor its dot/alias variants may leak
    assert!(
        !ids.iter().any(|id| id.contains("claude-sonnet-4")),
        "expired model and its aliases must be hidden, got: {ids:?}"
    );
    // All-expired aggregate must be hidden; mixed aggregate stays visible
    assert!(
        !ids.contains(&"dead-aggr"),
        "all-expired aggregate must be hidden, got: {ids:?}"
    );
    assert!(
        ids.contains(&"live-aggr"),
        "aggregate with live entry must remain visible, got: {ids:?}"
    );

    // Fallback to an expired model must be stripped from routed targets
    let parsed = ParsedRequestModel::parse("live-fallback");
    let targets = state.resolve_routed_targets(&parsed, None).unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].physical_model, "live-fallback");
}
