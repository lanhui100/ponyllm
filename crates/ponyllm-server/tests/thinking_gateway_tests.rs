#![allow(clippy::field_reassign_with_default)]

use axum::routing::post;
use axum::{Json, Router};
use parking_lot::Mutex;
use ponyllm_core::pool::*;
use ponyllm_protocol::common::ReasoningEffort;
use ponyllm_server::{create_app, AppState, GatewayConfig, ModelSpec, ProviderConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn test_thinking_scrubbing_for_non_reasoning_models() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    // Mock upstream server that inspects received payload
    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<serde_json::Value>| {
            let cap = captured_clone.clone();
            async move {
                cap.lock().push(req.clone());
                axum::Json(json!({
                    "id": "chatcmpl-test-123",
                    "object": "chat.completion",
                    "created": 1710000000,
                    "model": "gpt-4o",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "Hello!"
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 5,
                        "completion_tokens": 5,
                        "total_tokens": 10
                    }
                }))
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_upstream).await.unwrap();
    });

    let pool = Arc::new(KeyPool::new("openai", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-mock-key-123", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "openai".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "gpt-4o".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 2.5,
            cached_price: 1.25,
            output_price: 10.0,
            models: vec!["gpt-4o".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "gpt-4o".to_string(),
                tier: ModelTier::Standard,
                // gpt-4o defaults to Off, max Off
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Chat),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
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

    // 1. Send request with reasoning_effort in body
    let resp1 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "Hi"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);

    // 2. Send request with thinking in model name suffix
    let resp2 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o:high",
            "messages": [{"role": "user", "content": "Hi again"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);

    // 3. Send request with X-Pony-Thinking header
    let resp3 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .header("X-Pony-Thinking", "high")
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "Hi header"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp3.status(), 200);

    // 4. Send request with explicit reasoning_effort = "off"
    let resp4 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "Hi off"}],
            "reasoning_effort": "off"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp4.status(), 200);

    // Verify captured upstream payloads
    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 4);
    for (i, req) in reqs[0..3].iter().enumerate() {
        assert!(
            req.get("reasoning_effort").is_none() || req["reasoning_effort"].is_null(),
            "Request {} should not have reasoning_effort: {:?}",
            i,
            req
        );
        assert!(
            req.get("thinking").is_none() || req["thinking"].is_null(),
            "Request {} should not have thinking: {:?}",
            i,
            req
        );
        assert!(
            req.get("reasoning").is_none() || req["reasoning"].is_null(),
            "Request {} should not have reasoning: {:?}",
            i,
            req
        );
    }
    // Request 4 explicitly passed off, must transmit reasoning_effort: "none" and thinking: {type: disabled}
    assert_eq!(reqs[3]["reasoning_effort"], "none");
    assert_eq!(reqs[3]["thinking"]["type"], "disabled");
}

#[tokio::test]
async fn test_thinking_forwarding_and_clamping_for_reasoning_models() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<serde_json::Value>| {
            let cap = captured_clone.clone();
            async move {
                cap.lock().push(req.clone());
                axum::Json(json!({
                    "id": "chatcmpl-test-456",
                    "object": "chat.completion",
                    "created": 1710000000,
                    "model": "o3-mini",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "Reasoned response"
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 5,
                        "completion_tokens": 5,
                        "total_tokens": 10
                    }
                }))
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_upstream).await.unwrap();
    });

    let pool = Arc::new(KeyPool::new("openai", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-mock-key-123", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "openai".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "o3-mini".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 1.1,
            cached_price: 0.55,
            output_price: 4.4,
            models: vec!["o3-mini".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "o3-mini".to_string(),
                tier: ModelTier::Standard,
                thinking_default: Some(ReasoningEffort::Medium),
                thinking_max: Some(ReasoningEffort::Medium), // Ceiling clamped to Medium!
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Chat),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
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

    // 1. Request with High effort -> should be clamped to Medium
    let resp1 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "o3-mini",
            "messages": [{"role": "user", "content": "Solve math"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);

    // 2. Request with Low effort -> should remain Low (since Low <= Medium)
    let resp2 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "o3-mini",
            "messages": [{"role": "user", "content": "Solve easy math"}],
            "reasoning_effort": "low"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);

    // 3. Request with no effort specified -> should fallback to default (Medium)
    let resp3 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "o3-mini",
            "messages": [{"role": "user", "content": "Solve default"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp3.status(), 200);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0]["reasoning_effort"], "medium"); // clamped from high
    assert_eq!(reqs[1]["reasoning_effort"], "low"); // preserved low
    assert_eq!(reqs[2]["reasoning_effort"], "medium"); // fallback to default
}

#[tokio::test]
async fn test_cross_protocol_thinking_translation() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    // Mock Anthropic upstream server
    let mock_anthropic = Router::new().route(
        "/v1/messages",
        post(move |Json(req): Json<serde_json::Value>| {
            let cap = captured_clone.clone();
            async move {
                cap.lock().push(req.clone());
                axum::Json(json!({
                    "id": "msg-mock-123",
                    "type": "message",
                    "role": "assistant",
                    "content": [{
                        "type": "text",
                        "text": "Hello Anthropic"
                    }],
                    "model": "claude-opus-5",
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 10
                    }
                }))
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_anthropic)
            .await
            .unwrap();
    });

    let pool = Arc::new(KeyPool::new("anthropic", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-ant-mock", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "anthropic".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "claude-opus-5".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 15.0,
            cached_price: 1.5,
            output_price: 75.0,
            models: vec!["claude-opus-5".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "claude-opus-5".to_string(),
                tier: ModelTier::Flagship,
                thinking_default: Some(ReasoningEffort::Medium),
                thinking_max: Some(ReasoningEffort::High),
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Anthropic),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("anthropic", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Call OpenAI Chat endpoint, routed to Anthropic upstream with reasoning_effort
    let resp1 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "Explain quantum computing"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 1);
    let ant_req = &reqs[0];

    // Check that Anthropic upstream received thinking object with effort: high
    assert_eq!(ant_req["thinking"]["type"], "enabled");
    assert_eq!(ant_req["thinking"]["effort"], "high");
    assert_eq!(ant_req["reasoning_effort"], "high");
}

#[tokio::test]
async fn test_claude_opus_5_5_adaptive_thinking_gateway() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    // Mock Anthropic upstream server for claude-opus-5-5
    let mock_anthropic = Router::new().route(
        "/v1/messages",
        post(move |Json(req): Json<serde_json::Value>| {
            let cap = captured_clone.clone();
            async move {
                cap.lock().push(req.clone());
                axum::Json(json!({
                    "id": "msg-mock-5-5",
                    "type": "message",
                    "role": "assistant",
                    "content": [{
                        "type": "text",
                        "text": "Hello Adaptive Opus 5.5"
                    }],
                    "model": "claude-opus-5-5",
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 10
                    }
                }))
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_anthropic)
            .await
            .unwrap();
    });

    let pool = Arc::new(KeyPool::new(
        "anthropic-adaptive",
        RoutingStrategy::RoundRobin,
    ));
    pool.add_key(ApiKeyEntry::new("k1", "sk-ant-mock", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "anthropic-adaptive".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "claude-opus-5-5".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 15.0,
            cached_price: 1.5,
            output_price: 75.0,
            models: vec!["claude-opus-5-5".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "claude-opus-5-5".to_string(),
                tier: ModelTier::Flagship,
                thinking_default: Some(ReasoningEffort::High),
                thinking_max: Some(ReasoningEffort::High),
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Anthropic),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("anthropic-adaptive", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Call /v1/chat/completions with claude-opus-5-5
    let resp1 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "claude-opus-5-5",
            "messages": [{"role": "user", "content": "Explain adaptive reasoning"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);

    // 2. Call /v1/messages with claude-opus-5-5
    let resp2 = client
        .post(format!("http://{}/v1/messages", gateway_addr))
        .json(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "Messages API adaptive"}],
            "thinking": {
                "type": "enabled",
                "budget_tokens": 4096
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 2);

    // Verify reqs[0] (from Chat Completions)
    assert_eq!(reqs[0]["thinking"]["type"], "adaptive");
    assert!(reqs[0]["thinking"].get("effort").is_none());
    assert_eq!(reqs[0]["output_config"]["effort"], "high");

    // Verify reqs[1] (from Messages API, where client requested enabled/budget_tokens: 4096 -> mapped to ReasoningEffort::Medium -> adaptive output_config.effort = medium)
    assert_eq!(reqs[1]["thinking"]["type"], "adaptive");
    assert!(reqs[1]["thinking"].get("effort").is_none());
    assert_eq!(reqs[1]["output_config"]["effort"], "medium");
}

#[tokio::test]
async fn test_thinking_precedence_header_wins() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<serde_json::Value>| {
            let cap = captured_clone.clone();
            async move {
                cap.lock().push(req.clone());
                axum::Json(json!({
                    "id": "chatcmpl-test-789",
                    "object": "chat.completion",
                    "created": 1710000000,
                    "model": "deepseek-reasoner",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "Reasoned"
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 5,
                        "completion_tokens": 5,
                        "total_tokens": 10
                    }
                }))
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_upstream).await.unwrap();
    });

    let pool = Arc::new(KeyPool::new("deepseek", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-ds-mock", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "deepseek".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "deepseek-reasoner".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 0.55,
            cached_price: 0.14,
            output_price: 2.19,
            models: vec!["deepseek-reasoner".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "deepseek-reasoner".to_string(),
                tier: ModelTier::Flagship,
                thinking_default: Some(ReasoningEffort::Medium),
                thinking_max: Some(ReasoningEffort::High),
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Chat),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("deepseek", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // Body says "low", model says ":medium", header says "high"
    // Header MUST win -> "high"
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .header("X-Pony-Thinking", "high")
        .json(&json!({
            "model": "deepseek-reasoner:medium",
            "messages": [{"role": "user", "content": "Precedence test"}],
            "reasoning_effort": "low"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["reasoning_effort"], "high");
}

#[tokio::test]
async fn test_responses_upstream_thinking_serialization_omits_top_level_reasoning_effort() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    let mock_upstream = Router::new().route(
        "/v1/responses",
        post(move |Json(req): Json<serde_json::Value>| {
            let cap = captured_clone.clone();
            async move {
                cap.lock().push(req.clone());
                axum::Json(json!({
                    "id": "resp_test_123",
                    "object": "response",
                    "created_at": 1710000000,
                    "status": "completed",
                    "model": "fable-5.1",
                    "output": [{
                        "type": "message",
                        "id": "msg_test",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{
                            "type": "output_text",
                            "text": "Hello world"
                        }]
                    }],
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 5,
                        "total_tokens": 15
                    }
                }))
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, mock_upstream).await.unwrap();
    });

    let pool = Arc::new(KeyPool::new("zen-provider", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("test-key", "sk-test", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.api_key = "sk-pony-test".to_string();
    config.providers.insert(
        "zen-provider".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "fable-5.1".to_string(),
            strategy: "priority".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 0.0,
            cached_price: 0.0,
            output_price: 0.0,
            models: vec!["fable-5.1".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "fable-5.1".to_string(),
                tier: ModelTier::Flagship,
                thinking_default: Some(ReasoningEffort::High),
                thinking_max: Some(ReasoningEffort::High),
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Responses),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("zen-provider", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Send request with reasoning_effort in body to chat completions
    let resp1 = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .header("Authorization", "Bearer sk-pony-test")
        .json(&json!({
            "model": "fable-5.1",
            "messages": [{"role": "user", "content": "Hi"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);

    // 2. Send request to /v1/responses directly with reasoning_effort
    let resp2 = client
        .post(format!("http://{}/v1/responses", gateway_addr))
        .header("Authorization", "Bearer sk-pony-test")
        .json(&json!({
            "model": "fable-5.1",
            "input": "Hi directly",
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 2);
    for (i, req) in reqs.iter().enumerate() {
        // Must contain standard reasoning object with effort: high
        assert_eq!(
            req["reasoning"]["effort"], "high",
            "Request {} missing reasoning.effort",
            i
        );
        // Must NEVER contain top-level reasoning_effort
        assert!(
            req.get("reasoning_effort").is_none(),
            "Request {} must not contain top-level reasoning_effort: {:?}",
            i,
            req
        );
    }
}

#[tokio::test]
async fn test_antigravity_gemini3_thinking_suffix_routing() {
    let captured_requests = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = captured_requests.clone();

    let upstream_app = axum::Router::new().route(
        "/v1internal:streamGenerateContent",
        axum::routing::post(move |axum::extract::Json(body): axum::extract::Json<serde_json::Value>| {
            captured_clone.lock().push(body);
            async move {
                let sse_data = "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"routed response\"}]}}]}}\n\n";
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    sse_data,
                )
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, upstream_app).await.unwrap();
    });

    let pool = KeyPool::new("antigravity", RoutingStrategy::Priority);
    pool.add_key(ApiKeyEntry::new("ag-key-1", "sk-antigravity", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open; // F1 migration: default is now secured; these behavior tests opt into open mode
    config.providers.insert(
        "antigravity".to_string(),
        ProviderConfig {
            base_url: format!("http://{}", upstream_addr),
            default_model: "gemini-3.8-flash".to_string(),
            models: vec![
                "gemini-3.8-flash".to_string(),
                "gemini-3.8-flash-tiered".to_string(),
                "gemini-3.8-flash-low".to_string(),
                "gemini-3.8-flash-medium".to_string(),
                "gemini-3.8-flash-high".to_string(),
            ],
            strategy: "priority".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 0.0,
            cached_price: 0.0,
            output_price: 0.0,
            rate_limits: None,
            model_specs: vec![],
            default_protocol: Some(UpstreamProtocol::Antigravity),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("antigravity", Arc::new(pool));

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Explicit Low -> routes to -low
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gemini-3.8-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "low"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 2. Explicit Medium -> routes to -medium
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gemini-3.8-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "medium"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 3. Explicit High -> routes to -high
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gemini-3.8-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 4. No explicit reasoning_effort -> routes to -tiered (or default High if thinking_spec defaulted to High)
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "gemini-3.8-flash",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 5. Explicit Low via provider-prefixed syntax -> routes to -low
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "antigravity/gemini-3.8-flash",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning_effort": "low"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 5);
    assert_eq!(reqs[0]["model"], "gemini-3.8-flash-low");
    assert_eq!(reqs[1]["model"], "gemini-3.8-flash-medium");
    assert_eq!(reqs[2]["model"], "gemini-3.8-flash-high");
    // Request 4: when not explicitly requested, defaults to -tiered
    assert_eq!(reqs[3]["model"], "gemini-3.8-flash-tiered");
    // Request 5: provider-prefixed route with low effort
    assert_eq!(reqs[4]["model"], "gemini-3.8-flash-low");
}

#[tokio::test]
async fn test_deepseek_thinking_mode_reasoning_content_backfill() {
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_clone = captured_requests.clone();

    // Mock upstream server that captures forwarded request bodies
    let upstream_app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let captured = captured_clone.clone();
            async move {
                captured.lock().push(body);
                let stream_body = "data: {\"id\":\"chatcmpl-test\",\"object\":\"chat.completion.chunk\",\"created\":1234567,\"model\":\"deepseek-v4.1-flash-free\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-test\",\"object\":\"chat.completion.chunk\",\"created\":1234567,\"model\":\"deepseek-v4.1-flash-free\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(stream_body))
                    .unwrap()
            }
        }),
    );

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, upstream_app).await.unwrap();
    });

    let pool = Arc::new(KeyPool::new("opencode-zen", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("test-key", "sk-test", 1, 10));

    let mut config = GatewayConfig::default();
    config.auth_mode = ponyllm_config::AuthMode::Open;
    config.providers.insert(
        "opencode-zen".to_string(),
        ProviderConfig {
            rate_limits: None,
            base_url: format!("http://{}", upstream_addr),
            default_model: "deepseek-v4.1-flash-free".to_string(),
            strategy: "priority".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 0.0,
            cached_price: 0.0,
            output_price: 0.0,
            models: vec!["deepseek-v4.1-flash-free".to_string()],
            model_specs: vec![ModelSpec {
                rate_limits: None,
                priority: None,
                name: "deepseek-v4.1-flash-free".to_string(),
                tier: ModelTier::Standard,
                thinking_default: Some(ReasoningEffort::High),
                thinking_max: Some(ReasoningEffort::High),
                ..Default::default()
            }],
            default_protocol: Some(UpstreamProtocol::Chat),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(config));
    state.register_pool("opencode-zen", pool);

    let gateway_app = create_app(state);
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // Send a multi-turn chat request with tool calls where assistant messages lack `reasoning_content`
    let resp = client
        .post(format!("http://{}/v1/chat/completions", gateway_addr))
        .json(&json!({
            "model": "deepseek-v4.1-flash-free",
            "messages": [
                {"role": "user", "content": "run command"},
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "file.txt"},
                {
                    "role": "assistant",
                    "content": "Thinking about result",
                    "reasoning_content": "my thoughts",
                    "tool_calls": [{
                        "id": "call_2",
                        "type": "function",
                        "function": {"name": "bash", "arguments": "{\"command\":\"pwd\"}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call_2", "content": "/tmp"}
            ],
            "tools": [{
                "type": "function",
                "function": {"name": "bash", "parameters": {"type": "object"}}
            }]
        }))
        .send()
        .await
        .unwrap();

    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert_eq!(status, 200, "Response failed: {}", text);

    let reqs = captured_requests.lock().clone();
    assert_eq!(reqs.len(), 1);
    let forwarded_messages = reqs[0]["messages"].as_array().unwrap();

    // Verify first assistant message had missing reasoning_content backfilled to empty string ""
    assert_eq!(forwarded_messages[1]["role"], "assistant");
    assert_eq!(forwarded_messages[1]["reasoning_content"], "");

    // Verify second assistant message preserved its original reasoning_content
    assert_eq!(forwarded_messages[3]["role"], "assistant");
    assert_eq!(forwarded_messages[3]["reasoning_content"], "my thoughts");
}
