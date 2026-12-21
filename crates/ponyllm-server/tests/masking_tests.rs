//! Integration tests for Item 4 (P1): Bidirectional outbound prompt masking &
//! streaming response restoration (`Never mask` whitelist, route-consistent
//! deterministic placeholders, split-chunk SSE restoration, and per-key `force_masking`).

use axum::{
    body::Body,
    extract::State as AxumState,
    http::{HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use ponyllm_config::{generate_scoped_gateway_key, AuthCompat, AuthMode, KeyScope};
use ponyllm_core::{ApiKeyEntry, KeyPool, MaskingConfig, RoutingStrategy};
use ponyllm_server::{
    app::create_app,
    config::{GatewayConfig, ProviderConfig},
    state::AppState,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::net::TcpListener;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct EchoUpstreamState {
    captured_prompts: Arc<parking_lot::Mutex<Vec<String>>>,
}

async fn spawn_echo_openai_upstream() -> (String, EchoUpstreamState) {
    let st = EchoUpstreamState::default();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |AxumState(state): AxumState<EchoUpstreamState>, Json(body): Json<Value>| async move {
                    let is_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
                    let user_text = body
                        .get("messages")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.last())
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    state.captured_prompts.lock().push(user_text.clone());

                    let reply = format!("Echo: {user_text}");
                    if is_stream {
                        // Intentionally split the echoed string into tiny 4-char SSE deltas so
                        // `<<PONY_EMAIL_xxxxxxxx>>` is broken across multiple SSE frames!
                        let mut sse = String::new();
                        let chars: Vec<char> = reply.chars().collect();
                        for chunk in chars.chunks(4) {
                            let piece: String = chunk.iter().collect();
                            let frame = json!({
                                "id": "chatcmpl-mask-s1",
                                "object": "chat.completion.chunk",
                                "created": 1700000000,
                                "model": "m1",
                                "choices": [{
                                    "index": 0,
                                    "delta": { "content": piece },
                                    "finish_reason": Value::Null
                                }]
                            });
                            sse.push_str(&format!("data: {frame}\n\n"));
                        }
                        sse.push_str(
                            "data: {\"id\":\"chatcmpl-mask-s1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        );
                        sse.push_str("data: [DONE]\n\n");

                        let mut resp = Response::new(Body::from(sse));
                        resp.headers_mut().insert(
                            axum::http::header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        return resp;
                    }

                    let payload = json!({
                        "id": "chatcmpl-mask-1",
                        "object": "chat.completion",
                        "created": 1700000000,
                        "model": "m1",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": reply },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 12, "total_tokens": 24 }
                    });
                    (StatusCode::OK, Json(payload)).into_response()
                },
            ),
        )
        .with_state(st.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/v1"), st)
}

#[tokio::test]
async fn test_global_masking_json_and_split_sse_restoration() {
    let (upstream_url, cap) = spawn_echo_openai_upstream().await;

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-mask-key".to_string();
    cfg.masking = MaskingConfig {
        enabled: true,
        deterministic_salt: Some("test-route-salt".to_string()),
        builtins: vec!["email".into(), "ipv4".into(), "api_key".into()],
        never_mask: vec!["example.com".into(), "127.0.0.1".into()],
        custom_rules: vec![],
    };
    cfg.providers.insert(
        "p1".to_string(),
        ProviderConfig {
            base_url: upstream_url,
            models: vec!["m1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("p1", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "upstream-k1", 100, 100_000));
    state.register_pool("p1", pool);
    let app = create_app(state);

    let prompt = "Contact alice@corp.io (cc bob@example.com) from 10.20.30.40 via 127.0.0.1 using sk-prod_secret_9876543210";

    // 1. Non-streaming JSON request
    let req_json = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-mask-key")
        .body(Body::from(
            json!({
                "model": "m1",
                "messages": [{"role": "user", "content": prompt}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req_json).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-pony-masked-entities")
            .and_then(|v| v.to_str().ok()),
        Some("3")
    );
    let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"].as_str().unwrap(),
        format!("Echo: {prompt}")
    );

    // Verify what upstream actually saw: sensitive items masked, whitelisted preserved
    let sent_1 = cap.captured_prompts.lock()[0].clone();
    assert!(!sent_1.contains("alice@corp.io"));
    assert!(!sent_1.contains("10.20.30.40"));
    assert!(!sent_1.contains("sk-prod_secret_9876543210"));
    assert!(sent_1.contains("<<PONY_EMAIL_"));
    assert!(sent_1.contains("<<PONY_IP_"));
    assert!(sent_1.contains("<<PONY_SECRET_"));
    assert!(sent_1.contains("bob@example.com"));
    assert!(sent_1.contains("127.0.0.1"));

    // 2. Streaming SSE request (4-char split deltas) + deterministic placeholder check
    let req_sse = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-mask-key")
        .body(Body::from(
            json!({
                "model": "m1",
                "stream": true,
                "messages": [{"role": "user", "content": prompt}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp_sse = app.clone().oneshot(req_sse).await.unwrap();
    assert_eq!(resp_sse.status(), StatusCode::OK);
    assert_eq!(
        resp_sse
            .headers()
            .get("x-pony-masked-entities")
            .and_then(|v| v.to_str().ok()),
        Some("3")
    );
    let sse_bytes = axum::body::to_bytes(resp_sse.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let sse_text = String::from_utf8_lossy(&sse_bytes);

    let mut reassembled = String::new();
    for line in sse_text.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if data == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if let Some(c) = v["choices"][0]["delta"]["content"].as_str() {
                    reassembled.push_str(c);
                }
            }
        }
    }
    assert_eq!(reassembled, format!("Echo: {prompt}"));

    // Deterministic route-consistent placeholder: second request sent identical masked prompt
    let sent_2 = cap.captured_prompts.lock()[1].clone();
    assert_eq!(sent_1, sent_2);
}

#[tokio::test]
async fn test_per_key_force_masking_when_global_disabled() {
    let (upstream_url, cap) = spawn_echo_openai_upstream().await;

    let (strict_plain, mut strict_entry) = generate_scoped_gateway_key("key-strict", KeyScope::Inference);
    strict_entry.force_masking = true;
    let (normal_plain, normal_entry) = generate_scoped_gateway_key("key-normal", KeyScope::Inference);

    let mut cfg = GatewayConfig::default();
    cfg.auth_mode = AuthMode::Secured;
    cfg.auth_compat = AuthCompat::Strict;
    cfg.gateway_keys = vec![strict_entry, normal_entry];
    cfg.masking = MaskingConfig {
        enabled: false, // global masking OFF
        deterministic_salt: Some("per-key-salt".to_string()),
        builtins: vec!["email".into()],
        never_mask: vec![],
        custom_rules: vec![],
    };
    cfg.providers.insert(
        "p1".to_string(),
        ProviderConfig {
            base_url: upstream_url,
            models: vec!["m1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("p1", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "upstream-k1", 100, 100_000));
    state.register_pool("p1", pool);
    let app = create_app(state);

    let prompt = "Reach me at vip@secret-org.com";

    // 1. Normal key -> NOT masked upstream
    let req_normal = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {normal_plain}"))
        .body(Body::from(
            json!({
                "model": "m1",
                "messages": [{"role": "user", "content": prompt}]
            })
            .to_string(),
        ))
        .unwrap();
    let r1 = app.clone().oneshot(req_normal).await.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert!(r1.headers().get("x-pony-masked-entities").is_none());
    assert_eq!(cap.captured_prompts.lock()[0], prompt);

    // 2. Strict key (`force_masking = true`) -> MASKED upstream, RESTORED to client
    let req_strict = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {strict_plain}"))
        .body(Body::from(
            json!({
                "model": "m1",
                "messages": [{"role": "user", "content": prompt}]
            })
            .to_string(),
        ))
        .unwrap();
    let r2 = app.clone().oneshot(req_strict).await.unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        r2.headers()
            .get("x-pony-masked-entities")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let sent_strict = cap.captured_prompts.lock()[1].clone();
    assert!(!sent_strict.contains("vip@secret-org.com"));
    assert!(sent_strict.contains("<<PONY_EMAIL_"));

    let r2_bytes = axum::body::to_bytes(r2.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let r2_body: Value = serde_json::from_slice(&r2_bytes).unwrap();
    assert_eq!(
        r2_body["choices"][0]["message"]["content"].as_str().unwrap(),
        format!("Echo: {prompt}")
    );
}
