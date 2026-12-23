//! Integration and contract tests for Admin API write path & governance (WEB-06).
//!
//! Enforces:
//! - Governance 4 items:
//!   1. admin_write_enabled gate (returns 404 when false)
//!   2. If-Match optimistic concurrency control (missing/mismatch -> 412, match -> success)
//!   3. Write-before-backup to .bak file on disk
//!   4. Write queue lock serialization (no race conditions)
//! - Provider CUD (POST / DELETE, 409 conflict, 404 not found)
//! - Model CUD (POST / PUT / DELETE, 409 conflict, 404 not found)
//! - Key CUD:
//!   - Plaintext api_key returned ONCE in creation response with Cache-Control: no-store
//!   - Subsequent GET /api/admin/keys strictly desensitized (masked_key)
//!   - Hot-pool sync on DELETE
//! - Key dial-test:
//!   - 3s hard timeout
//!   - 200 OK -> success
//!   - 401 Unauthorized -> unauthorized error
//!   - 429 Rate Limit -> rate_limited error
//!   - >3s timeout -> timeout error
//!   - 404 on missing key

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ponyllm_config::{ConfigFile, KeySection, ModelConfig, ProviderSection};
use ponyllm_core::pool::{ApiKeyEntry, BillingMode, KeyPool, ModelTier, RoutingStrategy};
use ponyllm_server::admin_store::{ConfigStore, FileConfigStore};
use ponyllm_server::{create_app, AppState, GatewayConfig, ModelSpec, ProviderConfig};
use reqwest::StatusCode;
use tempfile::TempDir;

#[allow(dead_code)]
struct WriteTestHarness {
    pub addr: SocketAddr,
    pub state: Arc<AppState>,
    pub temp_dir: TempDir,
    pub config_path: String,
    pub api_key: String,
}

impl WriteTestHarness {
    async fn new(admin_write_enabled: bool) -> Self {
        // H2: admin probes to 127.0.0.1 mocks (dial-test matrix,
        // upstream-models) are legitimate test traffic. The egress guard
        // blocks loopback by default; this process-global hatch re-allows
        // loopback ONLY (private/metadata ranges stay blocked).
        std::env::set_var("PONYLLM_ALLOW_LOOPBACK_PROBE", "1");
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("ponyllm.toml");
        let api_key = "admin-secret-token".to_string();

        let raw_keys = vec![KeySection::new(
            "key-1",
            "sk-proj-live-token-abcdef1234567890",
            1,
            10,
        )];

        let provider_sec = ProviderSection {
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),

            rate_limits: None,
            base_url: "https://api.openai.com/v1".to_string(),
            default_model: "gpt-4o".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 2.5,
            cached_price: 1.25,
            output_price: 10.0,
            models: vec!["gpt-4o".to_string()],
            model_configs: vec![ModelConfig {
                rate_limits: None,
                priority: None,
                name: "gpt-4o".to_string(),
                tier: ModelTier::Standard,
                billing_mode: Some(BillingMode::Metered),
                context_window: "128K".to_string(),
                max_output: "16K".to_string(),
                input_types: vec!["text".to_string()],
                output_types: vec!["text".to_string()],
                input_price: Some(2.5),
                cached_price: Some(1.25),
                output_price: Some(10.0),
                pricing_mode: None,
                pricing_periods: Vec::new(),
                display_name: None,
                temperature: None,
                top_p: None,
                protocol: None,
                base_url: None,
                thinking_default: None,
                thinking_max: None,
                thinking_efforts: std::collections::BTreeMap::new(),
                proxy: None,
                timeout_secs: None,
                fallbacks: Vec::new(),
                expires_at: None,
                lifecycle_note: None,
            }],
            keys: raw_keys.clone(),
            default_protocol: None,
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            retry_policy: Default::default(),
            spend_caps: Vec::new(),
            fallback_base_urls: Vec::new(),
            off_until: None,
            ..Default::default()
        };

        let mut providers = HashMap::new();
        providers.insert("openai".to_string(), provider_sec);

        let mut config_file = ConfigFile::default();
        config_file.gateway.bind = "127.0.0.1:8080".to_string();
        config_file.gateway.api_key = api_key.clone();
        config_file.gateway.web_enabled = true;
        config_file.gateway.admin_write_enabled = admin_write_enabled;
        config_file.providers = providers;
        config_file.config_version = 0;

        config_file
            .save_to_path(config_path.to_str().unwrap())
            .unwrap();

        let mut gw_config = GatewayConfig::default();
        gw_config.bind_addr = "127.0.0.1:8080".to_string();
        gw_config.api_key = api_key.clone();
        gw_config.web_enabled = true;
        gw_config.admin_write_enabled = admin_write_enabled;

        let model_spec = ModelSpec {
            rate_limits: None,
            priority: None,
            name: "gpt-4o".to_string(),
            tier: ModelTier::Standard,
            context_window: "128K".to_string(),
            max_output: "16K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
            billing_mode: Some(BillingMode::Metered),
            input_price: Some(2.5),
            cached_price: Some(1.25),
            output_price: Some(10.0),
            pricing_mode: None,
            pricing_periods: Vec::new(),
            display_name: None,
            temperature: None,
            top_p: None,
            protocol: None,
            base_url: None,
            thinking_default: None,
            thinking_max: None,
            thinking_efforts: std::collections::BTreeMap::new(),
            proxy: None,
            timeout_secs: None,
            fallbacks: Vec::new(),
            expires_at: None,
            lifecycle_note: None,
        };

        gw_config.providers.insert(
            "openai".to_string(),
            ProviderConfig {
                egress_pool: vec![],
                egress_strategy: "round_robin".to_string(),

                rate_limits: None,
                base_url: "https://api.openai.com/v1".to_string(),
                default_model: "gpt-4o".to_string(),
                strategy: "round_robin".to_string(),
                billing_mode: BillingMode::Metered,
                input_price: 2.5,
                cached_price: 1.25,
                output_price: 10.0,
                models: vec!["gpt-4o".to_string()],
                model_specs: vec![model_spec],
                default_protocol: None,
                chat_url: None,
                responses_url: None,
                messages_url: None,
                proxy: None,
                timeout_secs: None,
                ttfb_timeout_secs: None,
                ..Default::default()
            },
        );

        let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
        let state = Arc::new(AppState::new(gw_config).with_config_store(store));

        let pool = Arc::new(KeyPool::new("openai", RoutingStrategy::RoundRobin));
        for k in &raw_keys {
            pool.add_key(ApiKeyEntry::new(&k.id, &k.api_key, k.priority, k.weight));
        }
        state.register_pool("openai", pool);

        let app = create_app(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        Self {
            addr,
            state,
            temp_dir,
            config_path: config_path.to_str().unwrap().to_string(),
            api_key,
        }
    }
}

// -----------------------------------------------------------------------------
// Test 1: admin_write_enabled gate (returns 404 on all write endpoints when off)
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_admin_write_disabled_gate() {
    let harness = WriteTestHarness::new(false).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    let endpoints = vec![
        (
            "POST",
            "/api/admin/providers",
            serde_json::json!({"name": "test", "base_url": "http://example.com"}),
        ),
        (
            "PUT",
            "/api/admin/providers/openai",
            serde_json::json!({"strategy": "speed"}),
        ),
        (
            "DELETE",
            "/api/admin/providers/openai",
            serde_json::json!({}),
        ),
        (
            "POST",
            "/api/admin/models",
            serde_json::json!({"provider": "openai", "name": "m1"}),
        ),
        (
            "PUT",
            "/api/admin/models/gpt-4o",
            serde_json::json!({"context_window": "256K"}),
        ),
        ("DELETE", "/api/admin/models/gpt-4o", serde_json::json!({})),
        ("POST", "/api/admin/models/gpt-4o/test", serde_json::json!({})),
        (
            "POST",
            "/api/admin/keys",
            serde_json::json!({"provider": "openai", "id": "k2", "api_key": "sec"}),
        ),
        ("DELETE", "/api/admin/keys/key-1", serde_json::json!({})),
        ("POST", "/api/admin/keys/key-1/test", serde_json::json!({})),
        // 聚合模型写面同样受 admin_write_enabled 门禁约束（fail-closed 404）。
        (
            "PUT",
            "/api/admin/aggregate-models",
            serde_json::json!({"aggregate_models": []}),
        ),
        // C1 regression: auth rotate must also honor the gate. The former
        // strategy PUT leg was retired together with /api/admin/strategy
        // (wave-2); the retired route is asserted 404 elsewhere.
        ("ROTATE", "/api/admin/auth/rotate", serde_json::json!({})),
    ];

    for (method, path, body) in endpoints {
        let url = format!("http://{}{}", harness.addr, path);
        let req = match method {
            "POST" => client.post(&url).json(&body),
            "PUT" => client.put(&url).json(&body),
            "ROTATE" => client.post(&url).json(&body),
            "DELETE" => client.delete(&url),
            _ => unreachable!(),
        };
        let resp = req
            .header("Authorization", &auth)
            .header("If-Match", "\"0\"")
            .send()
            .await
            .unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "Expected 404 for {} {} when write is disabled",
            method,
            path
        );
        let err: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], "admin_write_disabled");
    }

    // wave-2: the retired global strategy endpoint must 404 even WITH a valid
    // admin credential and the write gate open — and must NOT answer with the
    // gate's `admin_write_disabled` envelope (that would prove the route lives).
    for method in ["GET", "PUT", "POST", "DELETE"] {
        let url = format!("http://{}/api/admin/strategy", harness.addr);
        let req = match method {
            "GET" => client.get(&url),
            "PUT" => client
                .put(&url)
                .json(&serde_json::json!({"strategy": "speed"})),
            "POST" => client.post(&url).json(&serde_json::json!({})),
            _ => client.delete(&url),
        };
        let resp = req
            .header("Authorization", &auth)
            .header("If-Match", "*")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for {method} /api/admin/strategy with writes enabled"
        );
    }
}

// -----------------------------------------------------------------------------
// Test 1b: auth runs before the write gate (401 precedes 404)
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_auth_precedes_write_gate_on_provider_and_rotate() {
    // Gate open or closed, an unauthenticated caller must see 401, never the
    // gate's 404: auth_middleware wraps the whole api router.
    for admin_write_enabled in [true, false] {
        let harness = WriteTestHarness::new(admin_write_enabled).await;
        let client = reqwest::Client::new();

        let unauth_provider = client
            .put(format!(
                "http://{}/api/admin/providers/openai",
                harness.addr
            ))
            .json(&serde_json::json!({"default_model": "gpt-4o-mini"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauth_provider.status(),
            StatusCode::UNAUTHORIZED,
            "expected 401 for unauthenticated PUT provider (write={})",
            admin_write_enabled
        );

        let unauth_rotate = client
            .post(format!("http://{}/api/admin/auth/rotate", harness.addr))
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauth_rotate.status(),
            StatusCode::UNAUTHORIZED,
            "expected 401 for unauthenticated POST rotate (write={})",
            admin_write_enabled
        );
    }
}

// -----------------------------------------------------------------------------
// Test 2: If-Match optimistic concurrency control
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_if_match_validation() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);
    let url = format!("http://{}/api/admin/providers", harness.addr);
    let payload = serde_json::json!({
        "name": "anthropic",
        "base_url": "https://api.anthropic.com"
    });

    // 1. Missing If-Match header -> 412
    let resp = client
        .post(&url)
        .header("Authorization", &auth)
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "precondition_failed");

    // 2. Mismatched If-Match header -> 412
    let resp = client
        .post(&url)
        .header("Authorization", &auth)
        .header("If-Match", "\"99\"")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

    // 3. Matching If-Match header ("0") -> 201 Created
    let resp = client
        .post(&url)
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

// -----------------------------------------------------------------------------
// Test 3: Write-before-backup to .bak
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_write_before_backup_created() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    let backup_path = std::path::Path::new(&harness.config_path).with_extension("toml.bak");
    assert!(!backup_path.exists(), "Backup should not exist initially");

    // Perform a valid write operation
    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "name": "anthropic",
            "base_url": "https://api.anthropic.com"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Verify backup exists and contains initial provider "openai"
    assert!(backup_path.exists(), "Backup file must be created on write");
    let backup_content = std::fs::read_to_string(backup_path).unwrap();
    assert!(backup_content.contains("openai"));
    assert!(!backup_content.contains("anthropic"));
}

// -----------------------------------------------------------------------------
// Test 4: Provider CUD operations
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_provider_cud() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    // 1. Create Provider
    let create_resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "name": "google",
            "base_url": "https://generativelanguage.googleapis.com",
            "default_model": "gemini-1.5-pro",
            "billing_mode": "free"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: serde_json::Value = create_resp.json().await.unwrap();
    assert_eq!(created["name"], "google");
    assert_eq!(created["billing_mode"], "Free");

    // 2. Duplicate Provider returns 409 Conflict
    let dup_resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "name": "google",
            "base_url": "https://generativelanguage.googleapis.com"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::CONFLICT);

    // 2.1 Update Provider protocol and endpoints
    let update_resp = client
        .put(format!(
            "http://{}/api/admin/providers/google",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "strategy": "priority",
            "default_protocol": "messages",
            "chat_url": "https://custom-chat.example.com"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update_resp.status(), StatusCode::OK);
    let updated: serde_json::Value = update_resp.json().await.unwrap();
    assert_eq!(updated["strategy"], "priority");
    assert_eq!(updated["default_protocol"], "anthropic");
    assert_eq!(updated["chat_url"], "https://custom-chat.example.com");

    // 2.2 Clear endpoint by sending empty string
    let clear_resp = client
        .put(format!(
            "http://{}/api/admin/providers/google",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"2\"")
        .json(&serde_json::json!({
            "chat_url": ""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(clear_resp.status(), StatusCode::OK);
    let cleared: serde_json::Value = clear_resp.json().await.unwrap();
    assert!(cleared["chat_url"].is_null());

    // 2.3 If-Match precondition failure
    let conflict_resp = client
        .put(format!(
            "http://{}/api/admin/providers/google",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "strategy": "speed"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_resp.status(), StatusCode::PRECONDITION_FAILED);

    // 3. Delete Provider
    let del_resp = client
        .delete(format!(
            "http://{}/api/admin/providers/google",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"3\"")
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    // 3.1 Verify deleted provider is removed from telemetry stream
    let stream_resp = client
        .get(format!("http://{}/v1/telemetry/stream", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let stream_json: serde_json::Value = stream_resp.json().await.unwrap();
    assert!(
        stream_json["providers"].get("google").is_none(),
        "Deleted provider 'google' must not appear in /v1/telemetry/stream providers"
    );

    // 4. Delete non-existent provider returns 404
    let not_found_resp = client
        .delete(format!(
            "http://{}/api/admin/providers/non_existent",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"4\"")
        .send()
        .await
        .unwrap();
    assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);
}

// -----------------------------------------------------------------------------
// Test 5: Model CUD operations
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_model_cud() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    // 1. Create Model
    let create_resp = client
        .post(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "name": "gpt-4o-mini",
            "tier": "Light",
            "context_window": "128K",
            "thinking_default": "low",
            "input_types": ["text", "image"],
            "output_types": ["text"],
            "protocol": "chat",
            "base_url": "https://custom-model.endpoint.com",
            "priority": 7
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let m: serde_json::Value = create_resp.json().await.unwrap();
    assert_eq!(m["name"], "gpt-4o-mini");
    assert_eq!(m["tier"], "Light");
    assert_eq!(
        m["max_output"], "128K",
        "creating a model without max_output must default to 128K"
    );
    assert_eq!(m["input_types"], serde_json::json!(["text", "image"]));
    assert_eq!(m["output_types"], serde_json::json!(["text"]));
    assert_eq!(m["protocol"], "chat");
    assert_eq!(m["base_url"], "https://custom-model.endpoint.com");
    assert_eq!(m["priority"], 7);

    // 1b. Model list echoes max_output for the console editor
    let list_resp = client
        .get(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let listed: Vec<serde_json::Value> = list_resp.json().await.unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|row| row["name"] == "gpt-4o-mini")
            .expect("created model must be listed")["max_output"],
        "128K"
    );

    // 2. Duplicate Model returns 409
    let dup_resp = client
        .post(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "name": "gpt-4o-mini"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::CONFLICT);

    // 3. Update Model
    let update_resp = client
        .put(format!(
            "http://{}/api/admin/models/gpt-4o-mini",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "context_window": "256K",
            "max_output": "256K",
            "input_types": ["text", "image", "audio"],
            "output_types": ["text", "audio"],
            "base_url": "",
            "priority": 9
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update_resp.status(), StatusCode::OK);
    let updated: serde_json::Value = update_resp.json().await.unwrap();
    assert_eq!(updated["context_window"], "256K");
    assert_eq!(updated["max_output"], "256K");
    assert_eq!(
        updated["input_types"],
        serde_json::json!(["text", "image", "audio"])
    );
    assert_eq!(
        updated["output_types"],
        serde_json::json!(["text", "audio"])
    );
    assert!(updated["base_url"].is_null());
    assert_eq!(updated["priority"], 9);

    // 3b. Provider model listing echoes max_output for the console editor.
    let provider_list_resp = client
        .get(format!(
            "http://{}/api/admin/providers/openai/models",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(provider_list_resp.status(), StatusCode::OK);
    let provider_listed: Vec<serde_json::Value> = provider_list_resp.json().await.unwrap();
    assert_eq!(
        provider_listed
            .iter()
            .find(|row| row["name"] == "gpt-4o-mini")
            .expect("updated model must be listed under provider")["max_output"],
        "256K"
    );

    // 4. Delete Model
    let del_resp = client
        .delete(format!(
            "http://{}/api/admin/models/gpt-4o-mini?provider=openai",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"2\"")
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    // 5. Delete default model clears/reassigns default_model
    let del_default_resp = client
        .delete(format!(
            "http://{}/api/admin/models/gpt-4o?provider=openai",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"3\"")
        .send()
        .await
        .unwrap();
    assert_eq!(del_default_resp.status(), StatusCode::OK);

    // Verify provider models list is now empty and gpt-4o is gone
    let list_models_resp = client
        .get(format!(
            "http://{}/api/admin/providers/openai/models",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let remaining_models: Vec<serde_json::Value> = list_models_resp.json().await.unwrap();
    assert!(remaining_models.is_empty());
}

// -----------------------------------------------------------------------------
// Test 6: Key CUD with one-time plaintext and subsequent masking
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_key_cud_one_time_plaintext_and_masking() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    let raw_secret = "sk-proj-super-secret-key-12345678";

    // 1. Create Key returns plaintext once with no-store headers
    let create_resp = client
        .post(format!("http://{}/api/admin/keys", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "id": "key-brand-new",
            "api_key": raw_secret,
            "priority": 2,
            "weight": 50
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(create_resp.status(), StatusCode::CREATED);
    assert_eq!(
        create_resp.headers().get("cache-control").unwrap(),
        "no-store"
    );
    assert_eq!(create_resp.headers().get("pragma").unwrap(), "no-cache");

    let created: serde_json::Value = create_resp.json().await.unwrap();
    assert_eq!(created["id"], "key-brand-new");
    assert_eq!(
        created["api_key"], raw_secret,
        "Plaintext must be echoed once upon creation"
    );

    // 2. Subsequent GET /api/admin/keys returns desensitized masked_key
    let list_resp = client
        .get(format!("http://{}/api/admin/keys", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let keys: Vec<serde_json::Value> = list_resp.json().await.unwrap();
    let found = keys.iter().find(|k| k["id"] == "key-brand-new").unwrap();
    let masked = found["masked_key"].as_str().unwrap();

    assert_ne!(masked, raw_secret, "GET must never return plaintext secret");
    assert!(masked.contains("***"));
    assert!(masked.starts_with("sk-***"));

    // 3. Delete Key
    let del_resp = client
        .delete(format!(
            "http://{}/api/admin/keys/key-brand-new?provider=openai",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    // Verify key removed from pool
    let list_again = client
        .get(format!("http://{}/api/admin/keys", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let keys_after: Vec<serde_json::Value> = list_again.json().await.unwrap();
    assert!(!keys_after.iter().any(|k| k["id"] == "key-brand-new"));
}

// -----------------------------------------------------------------------------
// Test 7: Key Dial-Test with Mock Upstream Server
// -----------------------------------------------------------------------------
async fn spawn_mock_upstream() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    use axum::routing::get;
    let app = axum::Router::new()
        .route(
            "/ok/models",
            get(|| async { (StatusCode::OK, "models ok") }),
        )
        .route(
            "/auth_fail/models",
            get(|| async { (StatusCode::UNAUTHORIZED, "auth fail") }),
        )
        .route(
            "/rate_limited/models",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "rate limited") }),
        )
        .route(
            "/slow/models",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(3500)).await;
                (StatusCode::OK, "slow response")
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, handle)
}

#[tokio::test]
async fn test_key_dial_test_matrix() {
    let (mock_addr, _mock_handle) = spawn_mock_upstream().await;
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    // Setup providers pointing to mock upstream
    let test_cases = vec![
        ("prov-ok", format!("http://{}/ok", mock_addr), "k-ok"),
        (
            "prov-auth",
            format!("http://{}/auth_fail", mock_addr),
            "k-auth",
        ),
        (
            "prov-rate",
            format!("http://{}/rate_limited", mock_addr),
            "k-rate",
        ),
        ("prov-slow", format!("http://{}/slow", mock_addr), "k-slow"),
    ];

    let mut ver = 0;
    for (p_name, base_url, k_id) in &test_cases {
        // Add provider
        client
            .post(format!("http://{}/api/admin/providers", harness.addr))
            .header("Authorization", &auth)
            .header("If-Match", format!("\"{ver}\""))
            .json(&serde_json::json!({ "name": p_name, "base_url": base_url }))
            .send()
            .await
            .unwrap();
        ver += 1;

        // Add key
        client
            .post(format!("http://{}/api/admin/keys", harness.addr))
            .header("Authorization", &auth)
            .header("If-Match", format!("\"{ver}\""))
            .json(&serde_json::json!({
                "provider": p_name,
                "id": k_id,
                "api_key": "test-key-material"
            }))
            .send()
            .await
            .unwrap();
        ver += 1;
    }

    // 1. OK probe
    let resp = client
        .post(format!("http://{}/api/admin/keys/k-ok/test", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], true);
    assert_eq!(view["http_status"], 200);
    assert!(view["error_code"].is_null());

    // 2. Auth fail probe
    let resp = client
        .post(format!(
            "http://{}/api/admin/keys/k-auth/test",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], false);
    assert_eq!(view["http_status"], 401);
    assert_eq!(view["error_code"], "unauthorized");

    // 3. Rate limited probe
    let resp = client
        .post(format!(
            "http://{}/api/admin/keys/k-rate/test",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], false);
    assert_eq!(view["http_status"], 429);
    assert_eq!(view["error_code"], "rate_limited");

    // 4. Timeout probe (>=3s)
    let resp = client
        .post(format!(
            "http://{}/api/admin/keys/k-slow/test",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], false);
    assert_eq!(view["error_code"], "timeout");
    assert!(view["latency_ms"].as_u64().unwrap() >= 3000);

    // 5. Non-existent key probe returns 404
    let resp = client
        .post(format!(
            "http://{}/api/admin/keys/ghost-key/test",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// -----------------------------------------------------------------------------
// Test 7b: Model Dial-Test with Mock Upstream Server
// (admin-plane model availability probe; replaces the web console's direct
// data-plane /v1/chat/completions call — the JWT 401 → logout regression)
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_model_dial_test_matrix() {
    use axum::routing::post;
    let mock_app = axum::Router::new()
        .route(
            "/ok/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({
                        "id": "mock-1",
                        "choices": [{"message": {"role": "assistant", "content": "hi"}}]
                    })),
                )
            }),
        )
        .route(
            "/fail/v1/chat/completions",
            post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "upstream boom") }),
        );
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let _mock_handle = tokio::spawn(async move {
        axum::serve(mock_listener, mock_app).await.unwrap();
    });

    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);
    let mut ver = 0;

    // Provider prov-ok (healthy upstream) + model m-ok + key k-ok.
    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "name": "prov-ok",
            "base_url": format!("http://{}/ok", mock_addr),
            "default_model": "m-ok"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    let resp = client
        .post(format!("http://{}/api/admin/keys", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "provider": "prov-ok",
            "id": "k-ok",
            "api_key": "test-key-material"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    // Provider prov-fail (upstream 500) + model m-fail + key k-fail.
    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "name": "prov-fail",
            "base_url": format!("http://{}/fail", mock_addr),
            "default_model": "m-fail"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    let resp = client
        .post(format!("http://{}/api/admin/keys", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "provider": "prov-fail",
            "id": "k-fail",
            "api_key": "test-key-material"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    // 1. Healthy upstream -> 200, success=true, full structured view.
    let resp = client
        .post(format!("http://{}/api/admin/models/m-ok/test", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], true);
    assert_eq!(view["http_status"], 200);
    // latency_ms is a present, non-negative u64 (u64 is unsigned by type).
    assert!(view["latency_ms"].as_u64().is_some());
    assert!(view["error_code"].is_null());
    assert!(view["message"].as_str().unwrap().len() > 0);

    // 2. Upstream 5xx -> 200 + success=false + upstream_error (never a 5xx).
    let resp = client
        .post(format!("http://{}/api/admin/models/m-fail/test", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], false);
    assert_eq!(view["http_status"], 500);
    assert_eq!(view["error_code"], "upstream_error");

    // 3. Explicit ?provider= disambiguation: model not in that provider -> 404.
    let resp = client
        .post(format!(
            "http://{}/api/admin/models/m-ok/test?provider=prov-fail",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "model_not_found");

    // 4. Unknown provider with ?provider= -> 404 provider_not_found.
    let resp = client
        .post(format!(
            "http://{}/api/admin/models/m-ok/test?provider=ghost-prov",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "provider_not_found");

    // 5. Model exists in no provider -> 404 model_not_found.
    let resp = client
        .post(format!(
            "http://{}/api/admin/models/ghost-model/test",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "model_not_found");

    // 6. OpenCode Zen free model probe: injects opencode/1.18.35 UA and compliant x-opencode-session
    let zen_headers_received = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let zen_headers_clone = zen_headers_received.clone();
    let zen_mock_app = axum::Router::new().route(
        "/zen/v1/chat/completions",
        post(move |headers: axum::http::HeaderMap, _body: axum::Json<serde_json::Value>| {
            let ua = headers
                .get(axum::http::header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let ses = headers
                .get("x-opencode-session")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            zen_headers_clone.lock().unwrap().push((ua, ses));
            async {
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({
                        "id": "mock-zen-probe",
                        "choices": [{"message": {"role": "assistant", "content": "hi"}}]
                    })),
                )
            }
        }),
    );
    let zen_mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let zen_mock_addr = zen_mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(zen_mock_listener, zen_mock_app).await.unwrap();
    });

    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "name": "opencode-zen",
            "base_url": format!("http://{}/zen", zen_mock_addr),
            "default_model": "minimax-m2.5-free"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    let resp = client
        .post(format!("http://{}/api/admin/keys", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "provider": "opencode-zen",
            "id": "k-zen",
            "api_key": "test-key-material"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    let resp = client
        .post(format!(
            "http://{}/api/admin/models/minimax-m2.5-free/test",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let recorded = zen_headers_received.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let (ua, ses) = &recorded[0];
    assert!(
        ua.starts_with("opencode/1.18.35"),
        "OpenCode Zen free dial-test must inject opencode/1.18.35 User-Agent, got: '{}'",
        ua
    );
    assert!(
        ses.starts_with("ses_") && ses.len() == 30 && ses[4..].chars().all(|c| c.is_ascii_alphanumeric()),
        "OpenCode Zen free dial-test must inject valid ses_<26> x-opencode-session, got: '{}'",
        ses
    );
}

// -----------------------------------------------------------------------------
// Test 7c: Dial-test URL normalization for provider endpoint overrides
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_dial_test_normalizes_provider_endpoint_overrides() {
    use axum::routing::{get, post};
    let seen_paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_chat = seen_paths.clone();
    let seen_models = seen_paths.clone();
    let seen_resp = seen_paths.clone();
    let seen_msg = seen_paths.clone();
    let mock_app = axum::Router::new()
        .route(
            "/chat/v1/chat/completions",
            post(move |uri: axum::http::Uri| {
                let seen = seen_chat.clone();
                async move {
                    seen.lock().unwrap().push(uri.path().to_string());
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "choices": [{"message": {"role": "assistant", "content": "hi"}}]
                        })),
                    )
                }
            }),
        )
        .route(
            "/chat/v1/models",
            get(move |uri: axum::http::Uri| {
                let seen = seen_models.clone();
                async move {
                    seen.lock().unwrap().push(uri.path().to_string());
                    (StatusCode::OK, "models ok")
                }
            }),
        )
        .route(
            "/resp/v1/responses",
            post(move |uri: axum::http::Uri| {
                let seen = seen_resp.clone();
                async move {
                    seen.lock().unwrap().push(uri.path().to_string());
                    (StatusCode::OK, axum::Json(serde_json::json!({"id": "mock-resp"})))
                }
            }),
        )
        .route(
            "/msg/v1/messages",
            post(move |uri: axum::http::Uri| {
                let seen = seen_msg.clone();
                async move {
                    seen.lock().unwrap().push(uri.path().to_string());
                    (StatusCode::OK, axum::Json(serde_json::json!({"id": "mock-msg"})))
                }
            }),
        );
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let _mock_handle = tokio::spawn(async move {
        axum::serve(mock_listener, mock_app).await.unwrap();
    });

    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);
    let mut ver = 0;

    // Provider chat_url stored as a service root (the shape DeepSeek uses).
    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "name": "prov-chat",
            "base_url": format!("http://{}/chat", mock_addr),
            "chat_url": format!("http://{}/chat", mock_addr),
            "default_model": "m-chat"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    // Provider responses_url stored as a service root.
    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "name": "prov-resp",
            "base_url": format!("http://{}/resp-base", mock_addr),
            "responses_url": format!("http://{}/resp", mock_addr),
            "default_protocol": "responses",
            "default_model": "m-resp"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    // Provider messages_url stored as an Anthropic-style service root.
    let resp = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{ver}\""))
        .json(&serde_json::json!({
            "name": "prov-msg",
            "base_url": format!("http://{}/msg-base", mock_addr),
            "messages_url": format!("http://{}/msg", mock_addr),
            "default_protocol": "anthropic",
            "default_model": "m-msg"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    ver += 1;

    for (provider, key_id) in [
        ("prov-chat", "k-chat"),
        ("prov-resp", "k-resp"),
        ("prov-msg", "k-msg"),
    ] {
        let resp = client
            .post(format!("http://{}/api/admin/keys", harness.addr))
            .header("Authorization", &auth)
            .header("If-Match", format!("\"{ver}\""))
            .json(&serde_json::json!({
                "provider": provider,
                "id": key_id,
                "api_key": "test-key-material"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        ver += 1;
    }

    for (provider, model) in [
        ("prov-chat", "m-chat"),
        ("prov-resp", "m-resp"),
        ("prov-msg", "m-msg"),
    ] {
        let resp = client
            .post(format!(
                "http://{}/api/admin/models/{model}/test?provider={provider}",
                harness.addr
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            view["success"], true,
            "model dial-test for {provider} should succeed after URL normalization: {view}"
        );
    }

    // Key dial-test must derive `<normalized base>/models` from chat_url.
    let resp = client
        .post(format!("http://{}/api/admin/keys/k-chat/test", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        view["success"], true,
        "key dial-test should succeed after URL normalization: {view}"
    );

    let paths = seen_paths.lock().unwrap();
    for expected in [
        "/chat/v1/chat/completions",
        "/chat/v1/models",
        "/resp/v1/responses",
        "/msg/v1/messages",
    ] {
        assert!(
            paths.iter().any(|p| p == expected),
            "expected probed path {expected}; seen: {paths:?}"
        );
    }
}

// -----------------------------------------------------------------------------
// Test 8: Write queue serialization & concurrency safety
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_write_queue_concurrency() {
    let harness = WriteTestHarness::new(true).await;
    let auth = format!("Bearer {}", harness.api_key);
    let addr = harness.addr;

    // Concurrently add 10 models with If-Match: "*" wildcard
    let mut handles = Vec::new();
    for i in 0..10 {
        let auth = auth.clone();
        let handle = tokio::spawn(async move {
            let client = reqwest::Client::new();
            client
                .post(format!("http://{}/api/admin/models", addr))
                .header("Authorization", auth)
                .header("If-Match", "*")
                .json(&serde_json::json!({
                    "provider": "openai",
                    "name": format!("model-concurrent-{i}")
                }))
                .send()
                .await
                .unwrap()
        });
        handles.push(handle);
    }

    for h in handles {
        let resp = h.await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    // Verify all 10 models exist and config_version reached 10
    let store = FileConfigStore::new(&harness.config_path);
    let final_cfg = store.load().await.unwrap().0;
    assert_eq!(final_cfg.config_version, 10);
    assert_eq!(final_cfg.providers["openai"].models.len(), 11); // 1 initial + 10 added
}

#[tokio::test]
async fn test_model_sampling_and_pricing_overrides() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    // 1. Create with sampling + pricing overrides echoes them back
    let create_resp = client
        .post(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "name": "gpt-4o-mini",
            "display_name": "GPT-4o Mini",
            "temperature": 0.7,
            "top_p": 0.9,
            "input_price": 0.15,
            "cached_price": 0.075,
            "output_price": 0.6
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let m: serde_json::Value = create_resp.json().await.unwrap();
    assert_eq!(m["display_name"], "GPT-4o Mini");
    assert_eq!(m["temperature"], serde_json::json!(0.7));
    assert_eq!(m["top_p"], serde_json::json!(0.9));
    assert_eq!(m["input_price"], serde_json::json!(0.15));
    assert_eq!(m["cached_price"], serde_json::json!(0.075));
    assert_eq!(m["output_price"], serde_json::json!(0.6));

    // 2. Update overrides partially; untouched fields keep prior values
    let update_resp = client
        .put(format!(
            "http://{}/api/admin/models/gpt-4o-mini",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "temperature": 0.2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update_resp.status(), StatusCode::OK);
    let updated: serde_json::Value = update_resp.json().await.unwrap();
    assert_eq!(updated["temperature"], serde_json::json!(0.2));
    assert_eq!(updated["top_p"], serde_json::json!(0.9));
    assert_eq!(updated["input_price"], serde_json::json!(0.15));

    // 3. Out-of-range temperature rejected
    let bad_temp = client
        .post(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"2\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "name": "gpt-4o-bad",
            "temperature": 9.9
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_temp.status(), StatusCode::BAD_REQUEST);

    // 4. Negative price rejected
    let bad_price = client
        .put(format!(
            "http://{}/api/admin/models/gpt-4o-mini",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"2\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "input_price": -1.0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_price.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_provider_upstream_models() {
    use axum::routing::get;

    // Mock upstream: only /v1/models exists.
    let mock = axum::Router::new().route(
        "/v1/models",
        get(|| async {
            axum::Json(serde_json::json!({
                "object": "list",
                "data": [{"id": "m-b"}, {"id": "m-a"}, {"id": "m-a"}]
            }))
        }),
    );
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mock_listener, mock).await.unwrap();
    });
    let mock_base = format!("http://{}", mock_addr);

    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let api_key = "admin-secret-token".to_string();

    let key = || KeySection::new("k1", "sk-test-1234567890", 1, 10);
    let mut providers = HashMap::new();
    for (pname, base, proto) in [
        ("openai", format!("{}/v1", mock_base), None),
        ("weird", format!("{}/other", mock_base), None),
        (
            "claude",
            "https://api.anthropic.com".to_string(),
            Some(ponyllm_core::pool::UpstreamProtocol::Anthropic),
        ),
    ] {
        providers.insert(
            pname.to_string(),
            ProviderSection {
                egress_pool: vec![],
                egress_strategy: "round_robin".to_string(),

                rate_limits: None,
                base_url: base,
                default_model: "m-a".to_string(),
                strategy: "round_robin".to_string(),
                billing_mode: BillingMode::Metered,
                input_price: 0.0,
                cached_price: 0.0,
                output_price: 0.0,
                models: vec!["m-a".to_string()],
                model_configs: vec![],
                keys: vec![key()],
                default_protocol: proto,
                chat_url: None,
                responses_url: None,
                messages_url: None,
                proxy: None,
                timeout_secs: None,
                ttfb_timeout_secs: None,
                retry_policy: Default::default(),
                spend_caps: Vec::new(),
                fallback_base_urls: Vec::new(),
                off_until: None,
                ..Default::default()
            },
        );
    }
    let mut config_file = ConfigFile::default();
    config_file.gateway.bind = "127.0.0.1:8080".to_string();
    config_file.gateway.api_key = api_key.clone();
    config_file.gateway.admin_write_enabled = true;
    config_file.providers = providers;
    config_file
        .save_to_path(config_path.to_str().unwrap())
        .unwrap();

    let mut gw_config = GatewayConfig::default();
    gw_config.bind_addr = "127.0.0.1:8080".to_string();
    gw_config.api_key = api_key.clone();
    gw_config.admin_write_enabled = true;
    for (pname, psec) in &config_file.providers {
        gw_config.providers.insert(
            pname.clone(),
            ProviderConfig {
                egress_pool: vec![],
                egress_strategy: "round_robin".to_string(),

                rate_limits: None,
                base_url: psec.base_url.clone(),
                default_model: psec.default_model.clone(),
                strategy: psec.strategy.clone(),
                billing_mode: psec.billing_mode,
                input_price: 0.0,
                cached_price: 0.0,
                output_price: 0.0,
                models: psec.models.clone(),
                model_specs: vec![],
                default_protocol: psec.default_protocol,
                chat_url: None,
                responses_url: None,
                messages_url: None,
                proxy: None,
                timeout_secs: None,
                ttfb_timeout_secs: None,
                ..Default::default()
            },
        );
    }

    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw_config).with_config_store(store));
    let app = create_app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", api_key);

    // 1. OpenAI-style list: sorted, deduped ids
    let ok = client
        .get(format!(
            "http://{}/api/admin/providers/openai/upstream-models",
            addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let body: serde_json::Value = ok.json().await.unwrap();
    assert_eq!(body["source"], "upstream");
    assert_eq!(
        body["models"],
        serde_json::json!([{"id": "m-a"}, {"id": "m-b"}])
    );

    // 2. Base without a listable path -> 502, console falls back to manual entry
    let missing = client
        .get(format!(
            "http://{}/api/admin/providers/weird/upstream-models",
            addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_GATEWAY);

    // 3. Anthropic-native protocol -> 404 unsupported
    let unsupported = client
        .get(format!(
            "http://{}/api/admin/providers/claude/upstream-models",
            addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported.status(), StatusCode::NOT_FOUND);

    // 4. Unknown provider -> 404
    let gone = client
        .get(format!(
            "http://{}/api/admin/providers/nope/upstream-models",
            addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

// -----------------------------------------------------------------------------
// Test 7b: H2 egress guard — provider write path rejects SSRF targets
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_provider_write_rejects_ssrf_targets() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    for (name, base_url) in [
        ("evil-meta", "http://169.254.169.254/latest/meta-data/"),
        ("evil-priv", "http://10.0.0.5/v1"),
        ("evil-svc", "http://api.svc:8080/"),
        ("evil-file", "file:///etc/passwd"),
    ] {
        let resp = client
            .post(format!("http://{}/api/admin/providers", harness.addr))
            .header("Authorization", &auth)
            .header("If-Match", "\"0\"")
            .json(&serde_json::json!({ "name": name, "base_url": base_url }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for SSRF base_url {}",
            base_url
        );
        let err: serde_json::Value = resp.json().await.unwrap();
        let code = err["error"]["code"].as_str().unwrap_or("");
        assert!(
            code == "egress_blocked" || code == "invalid_provider_fields",
            "unexpected code {} for {}",
            code,
            base_url
        );
    }

    // H2 red-team: hostile proxy refused, local loopback proxy allowed.
    let bad_proxy = client
        .post(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "name": "evil-proxy",
            "base_url": "https://api.openai.com/v1",
            "proxy": "http://169.254.169.254:80"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_proxy.status(), StatusCode::BAD_REQUEST);
    let bad_proxy_err: serde_json::Value = bad_proxy.json().await.unwrap();
    assert_eq!(bad_proxy_err["error"]["code"], "egress_blocked");

    // H2 red-team: model-level hostile proxy refused as well.
    let bad_model_proxy = client
        .post(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "name": "evil-model",
            "proxy": "http://10.0.0.5:8080"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_model_proxy.status(), StatusCode::BAD_REQUEST);
    let bad_model_err: serde_json::Value = bad_model_proxy.json().await.unwrap();
    assert_eq!(bad_model_err["error"]["code"], "egress_blocked");
}

// -----------------------------------------------------------------------------
// Test 7c: H2 egress guard — dial-test refuses to dial blocked targets
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_dial_test_blocked_target_refused() {
    // Bypass the write-path guard by seeding the config file directly, then
    // verify the probe-time resolve-then-check still refuses to dial.
    // NOTE: no PONYLLM_ALLOW_LOOPBACK_PROBE bypass here can save metadata IPs.
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let api_key = "admin-secret-token".to_string();

    let provider_sec = ProviderSection {
        egress_pool: vec![],
        egress_strategy: "round_robin".to_string(),

        rate_limits: None,
        base_url: "http://169.254.169.254/".to_string(),
        default_model: "m".to_string(),
        strategy: "round_robin".to_string(),
        billing_mode: BillingMode::Metered,
        input_price: 0.0,
        cached_price: 0.0,
        output_price: 0.0,
        models: vec!["m".to_string()],
        model_configs: vec![],
        keys: vec![KeySection::new("k-meta", "sk-test-1234567890", 1, 10)],
        default_protocol: None,
        chat_url: None,
        responses_url: None,
        messages_url: None,
        proxy: None,
        timeout_secs: None,
        ttfb_timeout_secs: None,
        retry_policy: Default::default(),
        spend_caps: Vec::new(),
        fallback_base_urls: Vec::new(),
        off_until: None,
        ..Default::default()
    };
    let mut providers = HashMap::new();
    providers.insert("meta".to_string(), provider_sec);

    let mut config_file = ConfigFile::default();
    config_file.gateway.bind = "127.0.0.1:8080".to_string();
    config_file.gateway.api_key = api_key.clone();
    config_file.gateway.admin_write_enabled = true;
    config_file.providers = providers;
    config_file
        .save_to_path(config_path.to_str().unwrap())
        .unwrap();

    let mut gw_config = GatewayConfig::default();
    gw_config.bind_addr = "127.0.0.1:8080".to_string();
    gw_config.api_key = api_key.clone();
    gw_config.admin_write_enabled = true;
    gw_config.providers.insert(
        "meta".to_string(),
        ProviderConfig {
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),

            rate_limits: None,
            base_url: "http://169.254.169.254/".to_string(),
            default_model: "m".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 0.0,
            cached_price: 0.0,
            output_price: 0.0,
            models: vec!["m".to_string()],
            model_specs: vec![],
            default_protocol: None,
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            ..Default::default()
        },
    );

    let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
    let state = Arc::new(AppState::new(gw_config).with_config_store(store));
    let pool = Arc::new(KeyPool::new("meta", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k-meta", "sk-test-1234567890", 1, 10));
    state.register_pool("meta", pool);
    let app = create_app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{}/api/admin/keys/k-meta/test", addr))
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(view["success"], false);
    assert_eq!(view["error_code"], "egress_blocked");

    // upstream-models on the same seeded provider must also refuse.
    let um = client
        .get(format!(
            "http://{}/api/admin/providers/meta/upstream-models",
            addr
        ))
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
        .unwrap();
    assert_eq!(um.status(), StatusCode::BAD_REQUEST);
    let um_err: serde_json::Value = um.json().await.unwrap();
    assert_eq!(um_err["error"]["code"], "egress_blocked");
}

// -----------------------------------------------------------------------------
// Test: rate_limits read/write (M2, ADR 2026-09-30 quota governance kernel)
// -----------------------------------------------------------------------------
#[tokio::test]
async fn test_admin_rate_limits_write_read_and_persist() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    // Baseline: model view carries no rate_limits yet (optional field).
    let list = client
        .get(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let models: Vec<serde_json::Value> = list.json().await.unwrap();
    assert_eq!(models.len(), 1);
    assert!(
        models[0].get("rate_limits").is_none(),
        "baseline must omit rate_limits"
    );

    // 1. PUT model rate_limits (If-Match against config_version=0 -> save to 1).
    let put = client
        .put(format!("http://{}/api/admin/models/gpt-4o", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "provider": "openai",
            "rate_limits": {
                "rpm": 10,
                "tpm": 2_000_000,
                "window_secs": 60,
                "concurrency": 4,
                "count_cached": false
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::OK);
    let updated: serde_json::Value = put.json().await.unwrap();
    assert_eq!(updated["rate_limits"]["rpm"], 10);
    assert_eq!(updated["rate_limits"]["tpm"], 2_000_000);
    assert_eq!(updated["rate_limits"]["window_secs"], 60);
    assert_eq!(updated["rate_limits"]["concurrency"], 4);
    assert_eq!(updated["rate_limits"]["count_cached"], false);

    // 2. GET (list) reflects the write through the runtime mirror.
    let list = client
        .get(format!("http://{}/api/admin/models", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let models: Vec<serde_json::Value> = list.json().await.unwrap();
    let m = models.iter().find(|m| m["name"] == "gpt-4o").unwrap();
    assert_eq!(m["rate_limits"]["rpm"], 10);
    assert_eq!(m["rate_limits"]["count_cached"], false);

    // 3. GET provider/{name}/models also reflects it.
    let pm = client
        .get(format!(
            "http://{}/api/admin/providers/openai/models",
            harness.addr
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let pm_models: Vec<serde_json::Value> = pm.json().await.unwrap();
    assert_eq!(pm_models[0]["rate_limits"]["tpm"], 2_000_000);

    // 4. Persistence: the on-disk TOML (config store truth) carries it.
    let on_disk = std::fs::read_to_string(&harness.config_path).unwrap();
    assert!(
        on_disk.contains("rpm = 10") && on_disk.contains("window_secs = 60"),
        "rate_limits must be persisted to the config store: {}",
        on_disk
    );

    // 5. Provider-level default: PUT /api/admin/providers/{name} (ver 1 -> 2).
    let pp = client
        .put(format!(
            "http://{}/api/admin/providers/openai",
            harness.addr
        ))
        .header("Authorization", &auth)
        .header("If-Match", "\"1\"")
        .json(&serde_json::json!({
            "rate_limits": { "rpm": 60, "window_secs": 30 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pp.status(), StatusCode::OK);
    let pv: serde_json::Value = pp.json().await.unwrap();
    assert_eq!(pv["rate_limits"]["rpm"], 60);
    assert_eq!(pv["rate_limits"]["window_secs"], 30);

    let list = client
        .get(format!("http://{}/api/admin/providers", harness.addr))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let provs: Vec<serde_json::Value> = list.json().await.unwrap();
    let openai = provs.iter().find(|p| p["name"] == "openai").unwrap();
    assert_eq!(openai["rate_limits"]["rpm"], 60);
}

#[tokio::test]
async fn test_admin_rate_limits_rejects_zero_window() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);

    let resp = client
        .put(format!("http://{}/api/admin/models/gpt-4o", harness.addr))
        .header("Authorization", &auth)
        .header("If-Match", "\"0\"")
        .json(&serde_json::json!({
            "rate_limits": { "rpm": 5, "window_secs": 0 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_rate_limits");
}

/// 聚合模型（虚拟名 + 有序 `provider/model` 链）的管理面契约：
/// GET 回显、PUT 落盘且链序原样保留，以及四类非法输入被 400 拒绝。
#[tokio::test]
async fn test_aggregate_models_read_write_roundtrip_and_validation() {
    let harness = WriteTestHarness::new(true).await;
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", harness.api_key);
    let url = format!("http://{}/api/admin/aggregate-models", harness.addr);

    // 1. 初始为空，并带回当前 config_version。
    let resp = client
        .get(&url)
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["aggregate_models"], serde_json::json!([]));
    let v1 = body["config_version"].as_u64().unwrap();

    // 2. PUT 合法链：链序即执行序，原样回显。
    let resp = client
        .put(&url)
        .header("Authorization", &auth)
        .header("If-Match", format!("\"{v1}\""))
        .json(&serde_json::json!({
            "aggregate_models": [{
                "name": "deepseek-free",
                "chain": ["openai/gpt-4o"],
                "cooldown_secs": 90
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let saved: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(saved["aggregate_models"][0]["name"], "deepseek-free");
    assert_eq!(
        saved["aggregate_models"][0]["chain"],
        serde_json::json!(["openai/gpt-4o"])
    );
    let v2 = saved["config_version"].as_u64().unwrap();
    assert!(v2 > v1, "聚合配置写入必须推进 config_version");

    // 3. 读回与写入一致（不是只回显请求体）。
    let body: serde_json::Value = client
        .get(&url)
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["aggregate_models"][0]["cooldown_secs"], 90);
    assert_eq!(
        body["aggregate_models"][0]["chain"],
        serde_json::json!(["openai/gpt-4o"])
    );

    // 4. 非法输入逐条被拒，且不推进版本。
    let invalid_payloads = vec![
        // 空链：路由无法执行。
        serde_json::json!([{
            "name": "empty",
            "chain": [],
            "cooldown_secs": 90
        }]),
        // 重名（忽略大小写）。
        serde_json::json!([
            {"name": "dup", "chain": ["openai/gpt-4o"], "cooldown_secs": 90},
            {"name": "DUP", "chain": ["openai/gpt-4o"], "cooldown_secs": 90}
        ]),
        // 与物理模型同名：物理名永远优先，聚合会静默失效。
        serde_json::json!([{
            "name": "gpt-4o",
            "chain": ["openai/gpt-4o"],
            "cooldown_secs": 90
        }]),
        // 链项必须是 `provider/model`（裸名留给路由层宽松匹配，管理面强制显式）。
        serde_json::json!([{
            "name": "bare",
            "chain": ["gpt-4o"],
            "cooldown_secs": 90
        }]),
    ];
    for payload in invalid_payloads {
        let resp = client
            .put(&url)
            .header("Authorization", &auth)
            .header("If-Match", format!("\"{v2}\""))
            .json(&serde_json::json!({ "aggregate_models": payload }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "非法聚合配置必须被 400 拒绝"
        );
        let err: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], "invalid_aggregate_models");
    }
}
