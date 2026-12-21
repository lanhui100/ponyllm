//! Integration tests for Item 3 (P1): Data-plane 5-stage middleware pipeline:
//! `on_request` / `on_account` / `on_provider` / `on_sse_event` / `on_response`
//! + built-in middlewares + timeout Fail-Open.

use axum::{
    body::Body,
    extract::State as AxumState,
    http::{HeaderMap, HeaderValue, Request, StatusCode},
    response::Response,
    routing::post,
    Json, Router,
};
use ponyllm_core::{
    ApiKeyEntry, DataPlaneMiddleware, HookFuture, KeyPool, MiddlewareAction, MiddlewareContext,
    MiddlewareEntryConfig, MiddlewarePipeline, RoutingStrategy,
};
use ponyllm_server::{
    app::create_app,
    config::{GatewayConfig, ProviderConfig},
    state::AppState,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct CapturedUpstream {
    last_body: Arc<parking_lot::Mutex<Option<Value>>>,
    last_trace_header: Arc<parking_lot::Mutex<Option<String>>>,
    last_auth_header: Arc<parking_lot::Mutex<Option<String>>>,
}

async fn spawn_mock_openai_upstream() -> (String, CapturedUpstream) {
    let cap = CapturedUpstream::default();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |AxumState(st): AxumState<CapturedUpstream>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let is_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
                    *st.last_body.lock() = Some(body);
                    *st.last_trace_header.lock() = headers
                        .get("x-mw-trace")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *st.last_auth_header.lock() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);

                    if is_stream {
                        let sse = concat!(
                            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello SECRET_PII world\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        let mut resp = Response::new(Body::from(sse));
                        resp.headers_mut().insert(
                            axum::http::header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        return resp;
                    }

                    let payload = json!({
                        "id": "chatcmpl-mw1",
                        "object": "chat.completion",
                        "created": 1700000000,
                        "model": "m1",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "answer with SECRET_PII inside" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                    });
                    (StatusCode::OK, Json(payload)).into_response()
                },
            ),
        )
        .with_state(cap.clone());

    use axum::response::IntoResponse;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/v1"), cap)
}

#[tokio::test]
async fn test_five_stage_builtin_middlewares_json_and_sse() {
    let (upstream_url, cap) = spawn_mock_openai_upstream().await;

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-mw-key".to_string();
    cfg.middlewares = vec![
        MiddlewareEntryConfig {
            kind: "system_prompt_inject".to_string(),
            enabled: true,
            timeout_ms: None,
            params: json!({ "prompt": "Always reply in JSON." }),
        },
        MiddlewareEntryConfig {
            kind: "max_tokens_clamp".to_string(),
            enabled: true,
            timeout_ms: None,
            params: json!({ "max_tokens": 64 }),
        },
        MiddlewareEntryConfig {
            kind: "content_filter".to_string(),
            enabled: true,
            timeout_ms: None,
            params: json!({
                "block_keywords": ["BAN_ME"],
                "redact_keywords": ["SECRET_PII"],
                "replacement": "[MASKED]"
            }),
        },
        MiddlewareEntryConfig {
            kind: "header_inject".to_string(),
            enabled: true,
            timeout_ms: None,
            params: json!({
                "upstream_headers": { "x-mw-trace": "trace-42", "authorization": "Bearer HIJACK" },
                "response_headers": { "x-mw-custom": "ok" }
            }),
        },
        MiddlewareEntryConfig {
            kind: "request_audit_tag".to_string(),
            enabled: true,
            timeout_ms: None,
            params: json!({}),
        },
    ];
    cfg.providers.insert(
        "prov1".to_string(),
        ProviderConfig {
            base_url: upstream_url,
            default_model: "m1".to_string(),
            models: vec!["m1".to_string()],
            configured_key_ids: vec!["k1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("prov1", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("k1", "sk-real-upstream", 1, 10));
    state.register_pool("prov1", pool);
    let app = create_app(state);

    // 1. Non-streaming JSON: on_request + on_account + on_provider + on_response
    let req1 = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-mw-key")
        .body(Body::from(
            json!({
                "model": "m1",
                "max_tokens": 4096,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp1 = app.clone().oneshot(req1).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(
        resp1.headers().get("x-mw-custom").and_then(|v| v.to_str().ok()),
        Some("ok")
    );
    assert_eq!(
        resp1
            .headers()
            .get("x-pony-mw-pipeline")
            .and_then(|v| v.to_str().ok()),
        Some("active;provider=prov1")
    );
    let body1: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        body1["choices"][0]["message"]["content"],
        "answer with [MASKED] inside"
    );

    // Verify upstream saw clamped max_tokens, injected system prompt, safe header, and REAL auth
    let sent = cap.last_body.lock().clone().unwrap();
    assert_eq!(sent["max_tokens"], 64);
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][0]["content"], "Always reply in JSON.");
    assert_eq!(cap.last_trace_header.lock().as_deref(), Some("trace-42"));
    assert_eq!(
        cap.last_auth_header.lock().as_deref(),
        Some("Bearer sk-real-upstream")
    );

    // 2. Streaming SSE: on_sse_event redacts SECRET_PII in streamed delta
    let req2 = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-mw-key")
        .body(Body::from(
            json!({
                "model": "m1",
                "stream": true,
                "messages": [{"role": "user", "content": "stream please"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp2 = app.clone().oneshot(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let sse_bytes = axum::body::to_bytes(resp2.into_body(), usize::MAX)
        .await
        .unwrap();
    let sse_text = String::from_utf8_lossy(&sse_bytes);
    assert!(
        sse_text.contains("[MASKED]") && !sse_text.contains("SECRET_PII"),
        "SSE text was not redacted: {sse_text}"
    );

    // 3. Blocked keyword on /v1/messages -> 400 Anthropic error envelope
    let req3 = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", "gw-mw-key")
        .header("anthropic-version", "2023-06-01")
        .body(Body::from(
            json!({
                "model": "m1",
                "max_tokens": 32,
                "messages": [{"role": "user", "content": "please ban_me now"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp3 = app.oneshot(req3).await.unwrap();
    assert_eq!(resp3.status(), StatusCode::BAD_REQUEST);
    let body3: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp3.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body3["type"], "error");
    assert_eq!(body3["error"]["type"], "content_policy_violation");
}

#[derive(Debug)]
struct SlowFailOpenMw;

impl DataPlaneMiddleware for SlowFailOpenMw {
    fn name(&self) -> &str {
        "slow_e2e_mw"
    }
    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_millis(20))
    }
    fn on_request<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        _body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(MiddlewareAction::Reject {
                status: 500,
                code: "timeout_should_have_fired".to_string(),
                message: "must not reach".to_string(),
            })
        })
    }
}

#[tokio::test]
async fn test_slow_middleware_fails_open_end_to_end() {
    let (upstream_url, _) = spawn_mock_openai_upstream().await;
    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-mw-key".to_string();
    cfg.providers.insert(
        "prov1".to_string(),
        ProviderConfig {
            base_url: upstream_url,
            default_model: "m1".to_string(),
            models: vec!["m1".to_string()],
            configured_key_ids: vec!["k1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let mut pipe = MiddlewarePipeline::new();
    pipe.push(Arc::new(SlowFailOpenMw));
    let pipe = Arc::new(pipe);
    state.set_middleware_pipeline(pipe.clone());

    let pool = Arc::new(KeyPool::new("prov1", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("k1", "sk-real-upstream", 1, 10));
    state.register_pool("prov1", pool);
    let app = create_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-mw-key")
        .body(Body::from(
            json!({
                "model": "m1",
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(pipe.fail_open_count(), 1);
}
