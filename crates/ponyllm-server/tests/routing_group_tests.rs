//! Integration tests for Item 5 (P1): Nested Routing Groups (RoundRobin / Priority /
//! AutoStandIn) + System One Intent Classification Routing.

use axum::{
    body::Body,
    extract::State as AxumState,
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use ponyllm_core::{
    ApiKeyEntry, IntentClassifierMode, IntentRoutingConfig, IntentRule, KeyPool, RoutingGroupSpec,
    RoutingGroupStrategy, RoutingGroupTarget, RoutingStrategy,
};
use ponyllm_server::{
    app::create_app,
    config::{GatewayConfig, ProviderConfig},
    state::AppState,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn spawn_tagged_upstream(tag: &'static str) -> String {
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|AxumState(label): AxumState<&'static str>, Json(body): Json<Value>| async move {
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let payload = json!({
                    "id": format!("chatcmpl-{label}"),
                    "object": "chat.completion",
                    "created": 1700000000,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": format!("served-by:{label}:{model}") },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 }
                });
                (StatusCode::OK, Json(payload)).into_response()
            }),
        )
        .with_state(tag);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

fn add_provider(
    cfg: &mut GatewayConfig,
    state_pools: &mut Vec<(String, Arc<KeyPool>)>,
    name: &str,
    url: String,
    model: &str,
    off_until: Option<i64>,
) {
    cfg.providers.insert(
        name.to_string(),
        ProviderConfig {
            base_url: url,
            default_model: model.to_string(),
            models: vec![model.to_string()],
            off_until,
            ..Default::default()
        },
    );
    let pool = Arc::new(KeyPool::new(name, RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new(
        format!("{name}-k1"),
        format!("{name}-secret"),
        100,
        100_000,
    ));
    state_pools.push((name.to_string(), pool));
}

#[tokio::test]
async fn test_nested_routing_groups_auto_stand_in_and_intent_routing() {
    let url_a = spawn_tagged_upstream("p1").await;
    let url_b = spawn_tagged_upstream("p2").await;
    let url_c = spawn_tagged_upstream("p3").await;
    let url_paused = spawn_tagged_upstream("p4-paused").await;

    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-rg-key".to_string();
    let mut pools = Vec::new();
    add_provider(&mut cfg, &mut pools, "p1", url_a, "coder-a", None);
    add_provider(&mut cfg, &mut pools, "p2", url_b, "coder-b", None);
    add_provider(&mut cfg, &mut pools, "p3", url_c, "standin-fast", None);
    // Provider p4 is paused far in the future via `off_until`
    add_provider(
        &mut cfg,
        &mut pools,
        "p4",
        url_paused,
        "paused-model",
        Some(ponyllm_core::now_unix_secs_i64() + 3600),
    );

    cfg.routing_groups = vec![
        RoutingGroupSpec {
            name: "leaf-code".into(),
            strategy: RoutingGroupStrategy::RoundRobin,
            targets: vec![
                RoutingGroupTarget {
                    target: "p1/coder-a".into(),
                    weight: 1,
                    enabled: true,
                },
                RoutingGroupTarget {
                    target: "p2/coder-b".into(),
                    weight: 1,
                    enabled: true,
                },
            ],
            auto_stand_in: false,
            stand_in_models: vec![],
            cooldown_secs: 90,
        },
        RoutingGroupSpec {
            name: "tier-gold".into(),
            strategy: RoutingGroupStrategy::Priority,
            targets: vec![RoutingGroupTarget {
                target: "group:leaf-code".into(),
                weight: 1,
                enabled: true,
            }],
            auto_stand_in: false,
            stand_in_models: vec![],
            cooldown_secs: 90,
        },
        RoutingGroupSpec {
            name: "tier-standin".into(),
            strategy: RoutingGroupStrategy::Priority,
            targets: vec![RoutingGroupTarget {
                target: "p4/paused-model".into(),
                weight: 1,
                enabled: true,
            }],
            auto_stand_in: true,
            stand_in_models: vec!["standin-fast".into()],
            cooldown_secs: 90,
        },
    ];

    cfg.intent_routing = IntentRoutingConfig {
        enabled: true,
        mode: IntentClassifierMode::Heuristic,
        trigger_models: vec!["auto".into(), "intent".into()],
        classifier_model: None,
        classifier_timeout_ms: 800,
        rules: vec![
            IntentRule {
                intent: "coding".into(),
                target: "group:tier-gold".into(),
                keywords: vec!["rust".into()],
                min_prompt_chars: None,
            },
            IntentRule {
                intent: "translation".into(),
                target: "p3/standin-fast".into(),
                keywords: vec![],
                min_prompt_chars: None,
            },
        ],
        fallback_target: Some("p3/standin-fast".into()),
    };

    let state = Arc::new(AppState::new(cfg));
    for (name, pool) in pools {
        state.register_pool(&name, pool);
    }
    let app = create_app(state);

    // 1. Nested routing group (`tier-gold` -> `group:leaf-code` RoundRobin) alternates p1 -> p2
    let mut served = Vec::new();
    for _ in 0..2 {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .header("authorization", "Bearer gw-rg-key")
            .body(Body::from(
                json!({
                    "model": "tier-gold",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        served.push(v["choices"][0]["message"]["content"].as_str().unwrap().to_string());
    }
    assert_eq!(served, vec!["served-by:p1:coder-a", "served-by:p2:coder-b"]);

    // 2. AutoStandIn: `tier-standin` explicit target p4 is paused -> seamlessly degrades to p3/standin-fast
    let req_standin = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-rg-key")
        .body(Body::from(
            json!({
                "model": "tier-standin",
                "messages": [{"role": "user", "content": "need stand-in"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp_standin = app.clone().oneshot(req_standin).await.unwrap();
    assert_eq!(resp_standin.status(), StatusCode::OK);
    let b = axum::body::to_bytes(resp_standin.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(
        v["choices"][0]["message"]["content"].as_str().unwrap(),
        "served-by:p3:standin-fast"
    );

    // 3. System One Intent Routing: coding prompt on `model = "auto"` -> `tier-gold` (`p1/coder-a`)
    let req_code = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-rg-key")
        .body(Body::from(
            json!({
                "model": "auto",
                "messages": [{"role": "user", "content": "Refactor this Rust async fn to avoid borrow errors"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp_code = app.clone().oneshot(req_code).await.unwrap();
    assert_eq!(resp_code.status(), StatusCode::OK);
    let b = axum::body::to_bytes(resp_code.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&b).unwrap();
    let code_reply = v["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(
        code_reply == "served-by:p1:coder-a" || code_reply == "served-by:p2:coder-b",
        "expected coding group target, got {code_reply}"
    );

    // 4. System One Intent Routing: translation prompt on `model = "intent"` -> `p3/standin-fast`
    let req_tr = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-rg-key")
        .body(Body::from(
            json!({
                "model": "intent",
                "messages": [{"role": "user", "content": "请把下面这段文字翻译成英文"}]
            })
            .to_string(),
        ))
        .unwrap();
    let resp_tr = app.clone().oneshot(req_tr).await.unwrap();
    assert_eq!(resp_tr.status(), StatusCode::OK);
    let b = axum::body::to_bytes(resp_tr.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(
        v["choices"][0]["message"]["content"].as_str().unwrap(),
        "served-by:p3:standin-fast"
    );
}
