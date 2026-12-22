//! Integration tests for Item 7:
//! 1. Standard OTLP/HTTP JSON async batched trace exporter with dual-watermark backpressure.
//! 2. Vision Side-Model Fallback Bridge (image -> side vision model -> text-only primary model).

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use parking_lot::Mutex;
use ponyllm_core::{ApiKeyEntry, KeyPool, OtlpConfig, RoutingStrategy, VisionBridgeConfig};
use ponyllm_server::app::create_app;
use ponyllm_server::config::{GatewayConfig, ModelSpec, ProviderConfig};
use ponyllm_server::state::AppState;
use tower::ServiceExt;

#[tokio::test]
async fn otlp_exporter_batches_and_sends_standard_resource_spans() {
    let received_batches: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let received_headers: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));

    let rb = received_batches.clone();
    let rh = received_headers.clone();
    let collector_app = Router::new().route(
        "/v1/traces",
        post(
            move |headers: axum::http::HeaderMap, Json(payload): Json<serde_json::Value>| {
                let rb = rb.clone();
                let rh = rh.clone();
                async move {
                    rb.lock().push(payload);
                    rh.lock().push(
                        headers
                            .get("x-otlp-token")
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string()),
                    );
                    (StatusCode::OK, Json(serde_json::json!({})))
                }
            },
        ),
    );
    let collector_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let collector_addr = collector_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(collector_listener, collector_app).await.unwrap();
    });

    let upstream_app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(serde_json::json!({
                "id": "chatcmpl-otlp-1",
                "object": "chat.completion",
                "created": 1700000000,
                "model": "gpt-5-text",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok-otlp" },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14 }
            }))
        }),
    );
    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(upstream_listener, upstream_app).await.unwrap();
    });

    let mut headers = HashMap::new();
    headers.insert(
        "x-otlp-token".to_string(),
        "secret-collector-token".to_string(),
    );

    let mut providers = HashMap::new();
    providers.insert(
        "text_up".to_string(),
        ProviderConfig {
            base_url: format!("http://{}/v1", upstream_addr),
            default_model: "gpt-5-text".to_string(),
            models: vec!["gpt-5-text".to_string()],
            model_specs: vec![ModelSpec {
                name: "gpt-5-text".to_string(),
                input_types: vec!["text".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let cfg = GatewayConfig {
        api_key: "gw-otlp-key".to_string(),
        providers,
        otlp: OtlpConfig {
            enabled: true,
            endpoint: format!("http://{}/v1/traces", collector_addr),
            service_name: "ponyllm-it-test".to_string(),
            batch_size: 2,
            flush_interval_ms: 100,
            soft_watermark: 8,
            hard_watermark: 16,
            shed_normal_above_soft: true,
            export_timeout_ms: 3000,
            sample_rate: 1.0,
            headers,
        },
        ..Default::default()
    };

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("text_up", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-up-1", 100, 100_000));
    state.register_pool("text_up", pool);
    let app = create_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-otlp-key")
        .body(Body::from(
            serde_json::json!({
                "model": "text_up/gpt-5-text",
                "messages": [{ "role": "user", "content": "ping" }]
            })
            .to_string(),
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    for _ in 0..30 {
        if !received_batches.lock().is_empty() && state.otlp_exporter.stats().exported_spans >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let batches = received_batches.lock().clone();
    assert!(
        !batches.is_empty(),
        "expected OTLP collector to receive batch"
    );
    assert_eq!(
        batches[0]["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
        "ponyllm-it-test"
    );
    let spans = batches[0]["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert!(!spans.is_empty());
    assert_eq!(spans[0]["name"], "gen_ai.chat");
    assert_eq!(
        received_headers.lock()[0].as_deref(),
        Some("secret-collector-token")
    );
    assert!(state.otlp_exporter.stats().exported_spans >= 1);
}

#[tokio::test]
async fn vision_side_model_bridge_converts_image_for_text_only_primary() {
    let vision_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let text_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));

    let vc = vision_calls.clone();
    let vision_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let vc = vc.clone();
            async move {
                vc.lock().push(body);
                Json(serde_json::json!({
                    "id": "chatcmpl-vision-1",
                    "object": "chat.completion",
                    "created": 1700000000,
                    "model": "gpt-4o-vision",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "A whiteboard showing the equation E = mc^2."
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 50, "completion_tokens": 12, "total_tokens": 62 }
                }))
            }
        }),
    );
    let vision_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vision_addr = vision_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(vision_listener, vision_app).await.unwrap();
    });

    let tc = text_calls.clone();
    let text_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let tc = tc.clone();
            async move {
                tc.lock().push(body);
                Json(serde_json::json!({
                    "id": "chatcmpl-text-1",
                    "object": "chat.completion",
                    "created": 1700000001,
                    "model": "deepseek-text-only",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "That is Einstein's mass-energy equivalence formula."
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 30, "completion_tokens": 10, "total_tokens": 40 }
                }))
            }
        }),
    );
    let text_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let text_addr = text_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(text_listener, text_app).await.unwrap();
    });

    let mut providers = HashMap::new();
    providers.insert(
        "text_only_up".to_string(),
        ProviderConfig {
            base_url: format!("http://{}/v1", text_addr),
            default_model: "deepseek-text-only".to_string(),
            models: vec!["deepseek-text-only".to_string()],
            model_specs: vec![ModelSpec {
                name: "deepseek-text-only".to_string(),
                input_types: vec!["text".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    providers.insert(
        "vision_up".to_string(),
        ProviderConfig {
            base_url: format!("http://{}/v1", vision_addr),
            default_model: "gpt-4o-vision".to_string(),
            models: vec!["gpt-4o-vision".to_string()],
            model_specs: vec![ModelSpec {
                name: "gpt-4o-vision".to_string(),
                input_types: vec!["text".to_string(), "image".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    let cfg = GatewayConfig {
        api_key: "gw-vision-key".to_string(),
        providers,
        vision_bridge: VisionBridgeConfig {
            enabled: true,
            vision_model: "vision_up/gpt-4o-vision".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    let state = Arc::new(AppState::new(cfg));
    let p_text = Arc::new(KeyPool::new("text_only_up", RoutingStrategy::RoundRobin));
    p_text.add_key(ApiKeyEntry::new("tk1", "sk-text-1", 100, 100_000));
    state.register_pool("text_only_up", p_text);

    let p_vis = Arc::new(KeyPool::new("vision_up", RoutingStrategy::RoundRobin));
    p_vis.add_key(ApiKeyEntry::new("vk1", "sk-vision-1", 100, 100_000));
    state.register_pool("vision_up", p_vis);

    let app = create_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-vision-key")
        .body(Body::from(
            serde_json::json!({
                "model": "text_only_up/deepseek-text-only",
                "messages": [{
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Explain what is written on the board." },
                        { "type": "image_url", "image_url": { "url": "https://example.com/board.png" } }
                    ]
                }]
            })
            .to_string(),
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-pony-vision-bridged")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        resp.headers()
            .get("x-pony-vision-model")
            .and_then(|v| v.to_str().ok()),
        Some("gpt-4o-vision")
    );

    let vc_guard = vision_calls.lock();
    assert_eq!(vc_guard.len(), 1);
    assert!(vc_guard[0].to_string().contains("https://example.com/board.png"));

    let tc_guard = text_calls.lock();
    assert_eq!(tc_guard.len(), 1);
    let text_payload = tc_guard[0].to_string();
    assert!(!text_payload.contains("image_url"));
    assert!(text_payload.contains("E = mc^2"));
}
