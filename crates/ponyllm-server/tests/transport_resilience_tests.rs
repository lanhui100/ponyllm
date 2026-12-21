//! Integration tests for Item 2 (P0): Transport-layer resilience:
//! 1. Multi-Base-URL failover (`fallback_base_urls` + `BaseUrlHealthTracker`)
//! 2. HTTP/2 -> HTTP/1.1 fallback pinning (`Http1FallbackRegistry`)
//! 3. Timed pause & automatic wake-up (`off_until` on providers and upstream keys)
//! 4. Cascading gateway loop guard (`Via` self-loop + `X-Pony-Hops` max hops -> HTTP 508)

use axum::{
    body::Body,
    extract::State as AxumState,
    http::{HeaderMap, Request, StatusCode},
    routing::post,
    Json, Router,
};
use ponyllm_core::{
    now_unix_secs_i64, ApiKeyEntry, KeyPool, KeyState, RoutingStrategy,
};
use ponyllm_server::{
    app::create_app,
    config::{GatewayConfig, ProviderConfig},
    state::AppState,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::net::TcpListener;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct MockUpstreamStats {
    hits: Arc<AtomicUsize>,
    last_via: Arc<parking_lot::Mutex<Option<String>>>,
    last_hops: Arc<parking_lot::Mutex<Option<String>>>,
    last_auth: Arc<parking_lot::Mutex<Option<String>>>,
}

async fn spawn_mock_upstream(
    status: StatusCode,
    label: &'static str,
) -> (String, MockUpstreamStats) {
    let stats = MockUpstreamStats::default();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                move |AxumState(st): AxumState<MockUpstreamStats>,
                      headers: HeaderMap,
                      Json(_body): Json<Value>| async move {
                    st.hits.fetch_add(1, Ordering::SeqCst);
                    *st.last_via.lock() = headers
                        .get("via")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *st.last_hops.lock() = headers
                        .get("x-pony-hops")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *st.last_auth.lock() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);

                    if !status.is_success() {
                        return (
                            status,
                            Json(json!({ "error": { "message": format!("upstream {label} down") } })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": format!("chatcmpl-{label}"),
                            "object": "chat.completion",
                            "created": 1700000000,
                            "model": "test-model",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": format!("ok-from-{label}") },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8 }
                        })),
                    )
                },
            ),
        )
        .with_state(stats.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/v1"), stats)
}

fn chat_request(api_key: &str, model: &str, extra_headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {api_key}"));
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    builder
        .body(Body::from(
            json!({
                "model": model,
                "messages": [{"role": "user", "content": "ping"}]
            })
            .to_string(),
        ))
        .unwrap()
}

#[tokio::test]
async fn test_multi_base_url_failover_and_unhealthy_skip() {
    let (primary_url, primary_stats) = spawn_mock_upstream(StatusCode::BAD_GATEWAY, "primary").await;
    let (backup_url, backup_stats) = spawn_mock_upstream(StatusCode::OK, "backup").await;

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-secret".to_string();
    cfg.gateway_id = Some("gw-alpha".to_string());
    cfg.providers.insert(
        "p1".to_string(),
        ProviderConfig {
            base_url: primary_url.clone(),
            fallback_base_urls: vec![backup_url.clone()],
            default_model: "test-model".to_string(),
            models: vec!["test-model".to_string()],
            configured_key_ids: vec!["k1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("p1", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("k1", "sk-up-1", 1, 10));
    state.register_pool("p1", pool);
    let app = create_app(state.clone());

    // Request 1: hits primary (502), automatically fails over to backup (200)
    let resp1 = app
        .clone()
        .oneshot(chat_request("gw-secret", "test-model", &[]))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body1["choices"][0]["message"]["content"], "ok-from-backup");
    assert_eq!(primary_stats.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backup_stats.hits.load(Ordering::SeqCst), 1);
    assert!(state.base_url_health.is_unhealthy(&primary_url));

    // Request 2: primary is cooling down, so backup is dialed directly (primary hits stay 1)
    let resp2 = app
        .oneshot(chat_request("gw-secret", "test-model", &[]))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(primary_stats.hits.load(Ordering::SeqCst), 1);
    assert_eq!(backup_stats.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_http1_fallback_pinning_succeeds() {
    let (upstream_url, stats) = spawn_mock_upstream(StatusCode::OK, "h1-pinned").await;

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-secret".to_string();
    cfg.providers.insert(
        "p1".to_string(),
        ProviderConfig {
            base_url: upstream_url.clone(),
            default_model: "test-model".to_string(),
            models: vec!["test-model".to_string()],
            configured_key_ids: vec!["k1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    // Simulate a previous H2/TLS failure pinning this host to HTTP/1.1
    state.http1_fallback.mark_http1_fallback(&upstream_url);
    assert!(state.http1_fallback.should_use_http1(&upstream_url));

    let pool = Arc::new(KeyPool::new("p1", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("k1", "sk-up-1", 1, 10));
    state.register_pool("p1", pool);
    let app = create_app(state);

    let resp = app
        .oneshot(chat_request("gw-secret", "test-model", &[]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(stats.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_provider_and_key_off_until_pause_and_auto_wake() {
    let (url_a, stats_a) = spawn_mock_upstream(StatusCode::OK, "prov-a").await;
    let (url_b, stats_b) = spawn_mock_upstream(StatusCode::OK, "prov-b").await;
    let now = now_unix_secs_i64();

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-secret".to_string();
    // Provider A is paused until now + 3600
    cfg.providers.insert(
        "prov_a".to_string(),
        ProviderConfig {
            base_url: url_a,
            default_model: "test-model".to_string(),
            models: vec!["test-model".to_string()],
            configured_key_ids: vec!["ka1".to_string(), "ka2".to_string()],
            off_until: Some(now + 3600),
            ..Default::default()
        },
    );
    // Provider B is active (off_until in the past => auto-woken)
    cfg.providers.insert(
        "prov_b".to_string(),
        ProviderConfig {
            base_url: url_b,
            default_model: "test-model".to_string(),
            models: vec!["test-model".to_string()],
            configured_key_ids: vec!["kb1".to_string(), "kb2".to_string()],
            off_until: Some(now - 10),
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool_a = Arc::new(KeyPool::new("prov_a", RoutingStrategy::Priority));
    pool_a.add_key(ApiKeyEntry::new("ka1", "sk-a1", 1, 10));
    state.register_pool("prov_a", pool_a);

    // On prov_b: key kb1 (higher priority) is paused via off_until, kb2 is active
    let pool_b = Arc::new(KeyPool::new("prov_b", RoutingStrategy::Priority));
    let kb1 = ApiKeyEntry::new("kb1", "sk-b1-paused", 1, 10).with_off_until(Some(now + 3600));
    assert_eq!(kb1.current_state(), KeyState::CoolingDown);
    let kb2 = ApiKeyEntry::new("kb2", "sk-b2-active", 2, 10).with_off_until(Some(now - 5));
    assert_eq!(kb2.current_state(), KeyState::Active);
    pool_b.add_key(kb1);
    pool_b.add_key(kb2);
    state.register_pool("prov_b", pool_b);

    let app = create_app(state);
    let resp = app
        .oneshot(chat_request("gw-secret", "test-model", &[]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // prov_a was skipped; prov_b handled it using kb2 (not paused kb1)
    assert_eq!(stats_a.hits.load(Ordering::SeqCst), 0);
    assert_eq!(stats_b.hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        stats_b.last_auth.lock().as_deref(),
        Some("Bearer sk-b2-active")
    );
}

#[tokio::test]
async fn test_loop_guard_stamps_outbound_and_rejects_self_loop_and_max_hops() {
    let (upstream_url, stats) = spawn_mock_upstream(StatusCode::OK, "loop-ok").await;

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-secret".to_string();
    cfg.gateway_id = Some("edge-gw-1".to_string());
    cfg.max_hops = Some(3);
    cfg.providers.insert(
        "p1".to_string(),
        ProviderConfig {
            base_url: upstream_url,
            default_model: "test-model".to_string(),
            models: vec!["test-model".to_string()],
            configured_key_ids: vec!["k1".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("p1", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("k1", "sk-up-1", 1, 10));
    state.register_pool("p1", pool);
    let app = create_app(state);

    // 1. Fresh request -> succeeds & stamps Via + X-Pony-Hops: 1 upstream
    let resp_ok = app
        .clone()
        .oneshot(chat_request(
            "gw-secret",
            "test-model",
            &[("x-pony-outbound-hops", "0")], // spoofed internal header must be ignored
        ))
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    assert_eq!(
        stats.last_via.lock().as_deref(),
        Some("1.1 ponyllm/edge-gw-1")
    );
    assert_eq!(stats.last_hops.lock().as_deref(), Some("1"));

    // 2. Self-loop via `Via` header -> HTTP 508 Loop Detected (OpenAI envelope)
    let resp_self = app
        .clone()
        .oneshot(chat_request(
            "gw-secret",
            "test-model",
            &[
                ("via", "1.1 ponyllm/other-gw, 1.1 ponyllm/edge-gw-1"),
                ("x-pony-hops", "2"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp_self.status(), StatusCode::LOOP_DETECTED);
    let body_self: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_self.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body_self["error"]["type"], "loop_detected");

    // 3. Max hops exceeded on /v1/messages -> HTTP 508 Loop Detected (Anthropic envelope)
    let msg_req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", "gw-secret")
        .header("anthropic-version", "2023-06-01")
        .header("via", "1.1 ponyllm/upstream-a")
        .header("x-pony-hops", "3")
        .body(Body::from(
            json!({
                "model": "test-model",
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp_hops = app.oneshot(msg_req).await.unwrap();
    assert_eq!(resp_hops.status(), StatusCode::LOOP_DETECTED);
    let body_hops: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_hops.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body_hops["type"], "error");
    assert_eq!(body_hops["error"]["type"], "loop_detected");
    // Ensure upstream was NOT called for either rejected loop request
    assert_eq!(stats.hits.load(Ordering::SeqCst), 1);
}
