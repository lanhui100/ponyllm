//! Integration tests for configurable HTTP status retry/passthrough policy (P1-1).

use axum::{http::StatusCode, routing::post, Json, Router};
use ponyllm_core::error::CoreError;
use ponyllm_core::executor::{RetryPolicyConfig, UpstreamExecutor};
use ponyllm_core::pool::{ApiKeyEntry, KeyPool, KeyState, RoutingStrategy};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::net::TcpListener;

async fn spawn_mock(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{}/v1/chat/completions", addr)
}

#[tokio::test]
async fn pass_codes_bypass_retry_and_cooldown_on_429() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let hits_clone = hits_clone.clone();
            async move {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error": {"message": "rate limited"}})),
                )
            }
        }),
    );
    let url = spawn_mock(app).await;

    let pool = Arc::new(KeyPool::new("p-pass", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 1));
    pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 1));

    let policy = RetryPolicyConfig {
        retry_codes: vec![],
        pass_codes: vec![429],
        max_retries: None,
    };
    let executor = UpstreamExecutor::new(pool.clone(), 3).with_retry_policy(policy);
    let err = executor
        .execute_json_request(&url, &json!({"model": "m", "messages": []}))
        .await
        .unwrap_err();

    match err {
        CoreError::UpstreamStatusError { status, .. } => {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        }
        other => panic!("expected UpstreamStatusError(429), got {:?}", other),
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1, "must not retry pass_codes");
    assert_eq!(
        pool.get_key_status("k1"),
        Some(KeyState::Active),
        "pass_codes must not cool down the key"
    );
}

#[tokio::test]
async fn retry_codes_forces_failover_on_400_and_succeeds_on_second_key() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let hits_clone = hits_clone.clone();
            async move {
                let n = hits_clone.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"message": "transient upstream 400"}})),
                    )
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({"id": "ok-1", "choices": []})),
                    )
                }
            }
        }),
    );
    let url = spawn_mock(app).await;

    let pool = Arc::new(KeyPool::new("p-retry", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 1));
    pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 1));

    let policy = RetryPolicyConfig {
        retry_codes: vec![400],
        pass_codes: vec![],
        max_retries: None,
    };
    let executor = UpstreamExecutor::new(pool, 3).with_retry_policy(policy);
    let res = executor
        .execute_json_request(&url, &json!({"model": "m", "messages": []}))
        .await
        .expect("second key should succeed when 400 is in retry_codes");

    assert_eq!(res["id"], "ok-1");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn provider_max_retries_override_caps_attempts_below_pool_size() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let hits_clone = hits_clone.clone();
            async move {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": {"message": "bad gateway"}})),
                )
            }
        }),
    );
    let url = spawn_mock(app).await;

    let pool = Arc::new(KeyPool::new("p-cap", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 1));
    pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 1));
    pool.add_key(ApiKeyEntry::new("k3", "sk-3", 1, 1));

    let policy = RetryPolicyConfig {
        retry_codes: vec![],
        pass_codes: vec![],
        max_retries: Some(1),
    };
    let executor = UpstreamExecutor::new(pool, 3).with_retry_policy(policy);
    let err = executor
        .execute_json_request(&url, &json!({"model": "m", "messages": []}))
        .await
        .unwrap_err();

    assert!(matches!(err, CoreError::AllRetriesFailed { retries: 1, .. }));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "provider max_retries=Some(1) must cap attempts to 1 even with 3 keys"
    );
}
