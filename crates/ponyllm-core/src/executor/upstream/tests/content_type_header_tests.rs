use super::super::*;
use crate::pool::{KeyPool, RoutingStrategy};
use std::sync::{Arc, Mutex};

/// Regression: outbound requests must carry exactly one Content-Type
/// header. `build_headers` inserts it and the send path previously
/// appended a second copy, which strict upstreams (DeepSeek) reject with
/// HTTP 415.
#[tokio::test]
async fn outbound_requests_carry_single_content_type() {
    use axum::response::IntoResponse;
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_clone = seen.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |headers: axum::http::HeaderMap| {
            let seen = seen_clone.clone();
            async move {
                let values = headers
                    .get_all("content-type")
                    .iter()
                    .filter_map(|v| v.to_str().ok().map(str::to_string))
                    .collect::<Vec<_>>();
                seen.lock().unwrap().push(values);
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"ok": true})),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let endpoint = format!("http://{}/v1/chat/completions", addr);

    let pool = Arc::new(KeyPool::new("p", RoutingStrategy::Priority));
    pool.add_key(ApiKeyEntry::new("k1", "sk-k1", 1, 10));
    let body = serde_json::json!({"model": "m", "messages": []});
    let executor = UpstreamExecutor::new(pool, 1);

    executor
        .execute_json_request_with_key(&endpoint, &body)
        .await
        .unwrap();
    executor
        .execute_stream_request_with_timing_and_key(&endpoint, &body)
        .await
        .unwrap();

    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 2, "both request paths must hit upstream");
    for values in captured.iter() {
        assert_eq!(
            values.len(),
            1,
            "exactly one Content-Type header required, got: {values:?}"
        );
        assert_eq!(values[0], "application/json");
    }
}
