#![allow(clippy::field_reassign_with_default)]

use axum::routing::post;
use axum::{Json, Router};
use ponyllm_core::pool::*;
use ponyllm_server::{create_app, AppState, GatewayConfig, ProviderConfig};
use serde_json::json;
use std::sync::Arc;

fn make_mock_provider_config(
    base_url: &str,
    default_model: &str,
    models: Vec<&str>,
) -> ProviderConfig {
    ProviderConfig {
        egress_pool: vec![],
        egress_strategy: "round_robin".to_string(),
        rate_limits: None,
        base_url: base_url.to_string(),
        default_model: default_model.to_string(),
        strategy: "round_robin".to_string(),
        billing_mode: BillingMode::Metered,
        input_price: 0.50,
        cached_price: 0.25,
        output_price: 1.00,
        models: models.into_iter().map(|s| s.to_string()).collect(),
        model_specs: Vec::new(),
        default_protocol: None,
        chat_url: None,
        responses_url: None,
        messages_url: None,
        proxy: None,
        timeout_secs: None,
        ttfb_timeout_secs: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_gateway_chat_and_messages_endpoints() {
    // 1. Mock upstream server that handles OpenAI Chat format
    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(req): Json<serde_json::Value>| async move {
            let user_text = req["messages"][0]["content"].as_str().unwrap_or_default();
            axum::Json(json!({
                "id": "chatcmpl-mock-123",
                "object": "chat.completion",
                "created": 1710000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": format!("Echo: {}", user_text),
                        "reasoning_content": "Processed request"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 15,
                    "total_tokens": 25
                }
            }))
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_upstream).await.unwrap();
    });

    // 2. Setup ponyllm gateway state
    let pool = Arc::new(KeyPool::new("openai", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-mock-key-123456", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "openai".to_string(),
        make_mock_provider_config(&format!("http://{}", upstream_addr), "gpt-4o", vec![]),
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("openai", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 3. Test Health endpoint
    let health_resp = client
        .get(format!("http://{}/health", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(health_resp.status(), 200);

    // 4. Test OpenAI Chat endpoint (/v1/chat/completions)
    let chat_resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "Hello from Chat"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), 200);
    let chat_body: serde_json::Value = chat_resp.json().await.unwrap();
    assert_eq!(
        chat_body["choices"][0]["message"]["content"],
        "Echo: Hello from Chat"
    );

    // 5. Test Anthropic Messages endpoint (/v1/messages) translated to OpenAI upstream!
    let ant_resp = client
        .post(format!("http://{}/v1/messages", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "Hello from Claude Client"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ant_resp.status(), 200);
    let ant_body: serde_json::Value = ant_resp.json().await.unwrap();
    assert_eq!(ant_body["type"], "message");
    assert_eq!(ant_body["role"], "assistant");
    assert_eq!(ant_body["content"][0]["type"], "thinking");
    assert_eq!(ant_body["content"][1]["type"], "text");

    // 6. Test Root-level Messages endpoint (/messages without /v1 prefix)
    let root_ant_resp = client
        .post(format!("http://{}/messages", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "Hello via root /messages"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(root_ant_resp.status(), 200);

    // 7. Test Root-level Chat endpoint (/chat/completions without /v1 prefix)
    let root_chat_resp = client
        .post(format!("http://{}/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "Hello via root /chat/completions"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(root_chat_resp.status(), 200);

    // 8. Test Telemetry / Flight recorder endpoint
    let recorder_resp = client
        .get(format!("http://{}/v1/telemetry/recorder", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(recorder_resp.status(), 200);
    let recorder_body: serde_json::Value = recorder_resp.json().await.unwrap();
    assert!(recorder_body.as_array().unwrap().len() >= 4);
}

#[tokio::test]
async fn test_multi_provider_dynamic_model_routing() {
    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "deepseek".to_string(),
        make_mock_provider_config("https://api.deepseek.com", "deepseek-v4-flash", vec![]),
    );
    config.providers.insert(
        "deepseek-anthropic".to_string(),
        make_mock_provider_config(
            "https://api.deepseek.com/anthropic",
            "deepseek-v4-flash",
            vec![],
        ),
    );
    config.providers.insert(
        "openai".to_string(),
        make_mock_provider_config("https://api.openai.com", "gpt-4o", vec![]),
    );
    config.providers.insert(
        "anthropic".to_string(),
        make_mock_provider_config(
            "https://api.anthropic.com",
            "claude-3-7-sonnet-20250219",
            vec![],
        ),
    );

    let state = AppState::new(config);

    // 1. Exact default model match
    let (prov_ds, _) = state.resolve_provider("deepseek-v4-flash").unwrap();
    assert!(prov_ds.starts_with("deepseek"));

    let (prov_ant, _) = state
        .resolve_provider("claude-3-7-sonnet-20250219")
        .unwrap();
    assert_eq!(prov_ant, "anthropic");

    // 2. Prefix slash match
    let (prov_pref, _) = state.resolve_provider("openai/gpt-3.5-turbo").unwrap();
    assert_eq!(prov_pref, "openai");

    let (prov_ds_ant, _) = state
        .resolve_provider("deepseek-anthropic/deepseek-v4-flash")
        .unwrap();
    assert_eq!(prov_ds_ant, "deepseek-anthropic");

    // 3. Keyword heuristic match
    let (prov_gpt, _) = state.resolve_provider("gpt-4o-mini").unwrap();
    assert_eq!(prov_gpt, "openai");

    let (prov_cl, _) = state.resolve_provider("claude-3-5-sonnet").unwrap();
    assert_eq!(prov_cl, "anthropic");
}

#[tokio::test]
async fn test_anthropic_upstream_direct_and_cross_routing() {
    // 1. Mock upstream server that handles native Anthropic format at /v1/messages
    let mock_anthropic_upstream = Router::new().route(
        "/anthropic/v1/messages",
        post(|Json(req): Json<serde_json::Value>| async move {
            let user_text = req["messages"][0]["content"].as_str().unwrap_or_default();
            axum::Json(json!({
                "id": "msg_mock_999",
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "text",
                    "text": format!("Anthropic Echo: {}", user_text)
                }],
                "model": "deepseek-v4-flash",
                "stop_reason": "end_turn",
                "stop_sequence": null,
                "usage": {
                    "input_tokens": 12,
                    "output_tokens": 18
                }
            }))
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_anthropic_upstream)
            .await
            .unwrap();
    });

    // 2. Setup gateway pointing to deepseek-anthropic base_url (ends with /anthropic)
    let pool = Arc::new(KeyPool::new(
        "deepseek-anthropic",
        RoutingStrategy::Priority,
    ));
    pool.add_key(ApiKeyEntry::new("ds-key-1", "sk-ds-secret-123456", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "deepseek-anthropic".to_string(),
        make_mock_provider_config(
            &format!("http://{}/anthropic", upstream_addr),
            "deepseek-v4-flash",
            vec![],
        ),
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("deepseek-anthropic", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 3. Test Anthropic client requesting /v1/messages -> direct passthrough to Anthropic upstream!
    let ant_resp = client
        .post(format!("http://{}/v1/messages", gateway_addr))
        .json(&json!({
            "model": "deepseek-anthropic/deepseek-v4-flash",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "Direct Anthropic Test"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ant_resp.status(), 200);
    let ant_body: serde_json::Value = ant_resp.json().await.unwrap();
    assert_eq!(ant_body["type"], "message");
    assert_eq!(
        ant_body["content"][0]["text"],
        "Anthropic Echo: Direct Anthropic Test"
    );

    // 4. Test OpenAI Chat client requesting /v1/chat/completions -> translated to Anthropic upstream and back!
    let chat_resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "deepseek-anthropic/deepseek-v4-flash",
            "messages": [{"role": "user", "content": "Cross Chat Test"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), 200);
    let chat_body: serde_json::Value = chat_resp.json().await.unwrap();
    assert_eq!(
        chat_body["choices"][0]["message"]["content"],
        "Anthropic Echo: Cross Chat Test"
    );
}

#[tokio::test]
async fn test_gateway_models_endpoints() {
    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "deepseek".to_string(),
        make_mock_provider_config(
            "https://api.deepseek.com",
            "deepseek-v4-flash",
            vec!["deepseek-chat", "deepseek-reasoner"],
        ),
    );
    config.providers.insert(
        "openai".to_string(),
        make_mock_provider_config("https://api.openai.com", "gpt-4o", vec!["gpt-4o-mini"]),
    );

    let state = Arc::new(AppState::new(config));
    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Test GET /v1/models (OpenAI & Anthropic dual-compatible)
    let models_resp = client
        .get(format!("http://{}/v1/models", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(models_resp.status(), 200);
    let models_body: serde_json::Value = models_resp.json().await.unwrap();
    assert_eq!(models_body["object"], "list");
    assert_eq!(models_body["has_more"], false);
    let list = models_body["data"].as_array().unwrap();
    assert!(list.len() >= 5);

    // Check first model has both OpenAI and Anthropic fields
    let first_model = &list[0];
    assert!(first_model.get("id").is_some());
    assert_eq!(first_model["object"], "model");
    assert_eq!(first_model["type"], "model");
    assert!(first_model.get("display_name").is_some());
    assert!(first_model.get("created_at").is_some());

    // 2. Test GET /models (Root-level models endpoint)
    let root_models_resp = client
        .get(format!("http://{}/models", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(root_models_resp.status(), 200);
    let root_models_body: serde_json::Value = root_models_resp.json().await.unwrap();
    assert!(root_models_body["data"].as_array().unwrap().len() >= 5);

    // 3. Test GET /models/:model_id and /v1/models/:model_id for existing model
    let model_resp = client
        .get(format!("http://{}/models/deepseek-chat", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(model_resp.status(), 200);
    let model_body: serde_json::Value = model_resp.json().await.unwrap();
    assert_eq!(model_body["id"], "deepseek-chat");
    assert_eq!(model_body["owned_by"], "deepseek");
    assert_eq!(model_body["type"], "model");

    // 4. Test GET /v1/models/:model_id for non-existent model (404)
    let not_found_resp = client
        .get(format!(
            "http://{}/v1/models/non-existent-model",
            gateway_addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(not_found_resp.status(), 404);
}

#[tokio::test]
async fn test_gateway_auth_middleware() {
    let mut config = GatewayConfig::default();
    config.api_key = "sk-ponyllm-secret-123".to_string();
    config.providers.insert(
        "openai".to_string(),
        make_mock_provider_config("https://api.openai.com", "gpt-4o", vec![]),
    );

    let state = Arc::new(AppState::new(config));
    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Health check is always exempt from authentication
    let health_resp = client
        .get(format!("http://{}/health", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(health_resp.status(), 200);

    // 2. Request without auth header should be rejected with 401
    let unauth_resp = client
        .get(format!("http://{}/v1/models", gateway_addr))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), 401);
    let unauth_body: serde_json::Value = unauth_resp.json().await.unwrap();
    assert_eq!(unauth_body["error"]["code"], "invalid_api_key");

    // 3. Request with wrong Bearer token should be rejected with 401
    let wrong_token_resp = client
        .get(format!("http://{}/v1/models", gateway_addr))
        .header("Authorization", "Bearer wrong-key")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_token_resp.status(), 401);

    // 4. Request with valid OpenAI Bearer token should succeed
    let openai_auth_resp = client
        .get(format!("http://{}/v1/models", gateway_addr))
        .header("Authorization", "Bearer sk-ponyllm-secret-123")
        .send()
        .await
        .unwrap();
    assert_eq!(openai_auth_resp.status(), 200);

    // 5. Request with valid Anthropic x-api-key header should succeed
    let ant_auth_resp = client
        .get(format!("http://{}/models", gateway_addr))
        .header("x-api-key", "sk-ponyllm-secret-123")
        .send()
        .await
        .unwrap();
    assert_eq!(ant_auth_resp.status(), 200);

    // 6. Lowercase "bearer " scheme is accepted (RFC 6750 scheme is case-insensitive)
    let lower_bearer_resp = client
        .get(format!("http://{}/v1/models", gateway_addr))
        .header("Authorization", "bearer sk-ponyllm-secret-123")
        .send()
        .await
        .unwrap();
    assert_eq!(lower_bearer_resp.status(), 200);

    // 7. Plain token without scheme also accepted (gateway convenience)
    let plain_token_resp = client
        .get(format!("http://{}/v1/models", gateway_addr))
        .header("Authorization", "sk-ponyllm-secret-123")
        .send()
        .await
        .unwrap();
    assert_eq!(plain_token_resp.status(), 200);
}

#[tokio::test]
async fn test_model_default_sampling_applied() {
    // Mock upstream echoes the sampling params it actually received.
    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(req): Json<serde_json::Value>| async move {
            let temp = req.get("temperature").cloned().unwrap_or(serde_json::Value::Null);
            let top_p = req.get("top_p").cloned().unwrap_or(serde_json::Value::Null);
            axum::Json(json!({
                "id": "chatcmpl-mock-sampling",
                "object": "chat.completion",
                "created": 1710000000,
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": format!("t={:.6} p={:.6}", temp.as_f64().unwrap_or(-1.0), top_p.as_f64().unwrap_or(-1.0))
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }))
        }),
    );
    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_upstream).await.unwrap();
    });

    let pool = Arc::new(KeyPool::new("openai", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-mock-key-123456", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    let mut prov = make_mock_provider_config(
        &format!("http://{}", upstream_addr),
        "gpt-4o",
        vec!["gpt-4o"],
    );
    prov.model_specs.push(ponyllm_server::ModelSpec {
        rate_limits: None,
        priority: None,
        name: "gpt-4o".to_string(),
        temperature: Some(0.7),
        top_p: Some(0.9),
        ..Default::default()
    });
    config.providers.insert("openai".to_string(), prov);

    let state = Arc::new(AppState::new(config));
    state.register_pool("openai", pool);
    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // 1. Omitted sampling params -> model defaults reach upstream
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "t=0.700000 p=0.900000"
    );

    // 2. Explicit request values win over model defaults
    let resp2 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "temperature": 0.1,
            "top_p": 0.2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    let body2: serde_json::Value = resp2.json().await.unwrap();
    assert_eq!(
        body2["choices"][0]["message"]["content"],
        "t=0.100000 p=0.200000"
    );
}

#[tokio::test]
async fn test_gateway_ttfb_timeout_returns_503_and_provider_override() {
    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(_): Json<serde_json::Value>| async move {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            axum::Json(json!({
                "id": "chatcmpl-mock-slow",
                "object": "chat.completion",
                "created": 1710000000,
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "slow response"
                    },
                    "finish_reason": "stop"
                }]
            }))
        }),
    );
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mock_listener, mock_upstream).await.unwrap();
    });

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.max_retries = 1;

    // Provider 1: tight TTFB timeout of 1 second
    let mut p_slow = make_mock_provider_config(
        &format!("http://{}", mock_addr),
        "test-model",
        vec!["slow-model"],
    );
    p_slow.ttfb_timeout_secs = Some(1);
    config.providers.insert("slow_prov".to_string(), p_slow);

    // Provider 2: TTFB timeout disabled (0)
    let mut p_disabled = make_mock_provider_config(
        &format!("http://{}", mock_addr),
        "test-model",
        vec!["disabled-model"],
    );
    p_disabled.ttfb_timeout_secs = Some(0);
    config
        .providers
        .insert("disabled_prov".to_string(), p_disabled);

    let state = Arc::new(AppState::new(config));
    let pool_slow = Arc::new(KeyPool::new("slow_prov", RoutingStrategy::RoundRobin));
    pool_slow.add_key(ApiKeyEntry::new("k1", "sk-test", 1, 10));
    state.register_pool("slow_prov", pool_slow);

    let pool_disabled = Arc::new(KeyPool::new("disabled_prov", RoutingStrategy::RoundRobin));
    pool_disabled.add_key(ApiKeyEntry::new("k2", "sk-test", 1, 10));
    state.register_pool("disabled_prov", pool_disabled);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // 1. Request to slow-model (1s TTFB) against 1.2s upstream must fail with 503
    let resp_slow = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "slow-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_slow.status(), 503);
    let body_slow: serde_json::Value = resp_slow.json().await.unwrap();
    assert_eq!(body_slow["error"]["code"], "upstream_unavailable");
    assert!(
        body_slow["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TTFB timeout"),
        "expected TTFB timeout in error message, got: {:?}",
        body_slow
    );

    // 2. Request to disabled-model (TTFB disabled = 0) against 1.2s upstream must succeed with 200
    let resp_ok = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "disabled-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), 200);
    let body_ok: serde_json::Value = resp_ok.json().await.unwrap();
    assert_eq!(body_ok["choices"][0]["message"]["content"], "slow response");
}
