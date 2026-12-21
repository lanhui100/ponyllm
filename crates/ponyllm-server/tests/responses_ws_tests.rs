//! Integration tests for Item 6 (P2): Responses API upstream WebSocket persistent
//! connection pool, incremental delta forwarding, silent Ping/Pong liveness probe,
//! and seamless fallback to full HTTP.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use ponyllm_core::{ApiKeyEntry, KeyPool, ResponsesWsConfig, RoutingStrategy};
use ponyllm_server::{
    app::create_app,
    config::{GatewayConfig, ProviderConfig},
    state::AppState,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn read_ws_client_frame<S: AsyncRead + Unpin>(s: &mut S) -> Option<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 2];
    s.read_exact(&mut hdr).await.ok()?;
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let len7 = (hdr[1] & 0x7F) as usize;
    let len = match len7 {
        0..=125 => len7,
        126 => {
            let mut b = [0u8; 2];
            s.read_exact(&mut b).await.ok()?;
            u16::from_be_bytes(b) as usize
        }
        _ => {
            let mut b = [0u8; 8];
            s.read_exact(&mut b).await.ok()?;
            u64::from_be_bytes(b) as usize
        }
    };
    let mask = if masked {
        let mut m = [0u8; 4];
        s.read_exact(&mut m).await.ok()?;
        Some(m)
    } else {
        None
    };
    let mut data = vec![0u8; len];
    s.read_exact(&mut data).await.ok()?;
    if let Some(m) = mask {
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }
    Some((opcode, data))
}

async fn write_ws_server_frame<S: AsyncWrite + Unpin>(s: &mut S, opcode: u8, payload: &[u8]) {
    let mut out = Vec::with_capacity(10 + payload.len());
    out.push(0x80 | opcode);
    if payload.len() <= 125 {
        out.push(payload.len() as u8);
    } else {
        out.push(126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(payload);
    let _ = s.write_all(&out).await;
}

async fn spawn_mock_responses_ws_upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let Some(sec_key) = req.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                }) else {
                    return;
                };
                let accept = ponyllm_core::responses_ws::compute_ws_accept(&sec_key);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                if sock.write_all(resp.as_bytes()).await.is_err() {
                    return;
                }

                let mut turn = 0u32;
                while let Some((op, data)) = read_ws_client_frame(&mut sock).await {
                    match op {
                        0x9 => write_ws_server_frame(&mut sock, 0xA, &data).await,
                        0x1 => {
                            turn += 1;
                            let v: Value = serde_json::from_slice(&data).unwrap();
                            let inc = v
                                .get("incremental")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let rid = format!("resp_srv_{turn}");
                            let delta = json!({
                                "type": "response.output_text.delta",
                                "delta": format!("ws-turn-{turn}-inc-{inc}")
                            });
                            let done = json!({
                                "type": "response.completed",
                                "response": {
                                    "id": rid,
                                    "object": "response",
                                    "status": "completed",
                                    "model": "gpt-5",
                                    "output": [{
                                        "type": "message",
                                        "role": "assistant",
                                        "content": [{
                                            "type": "output_text",
                                            "text": format!("ws-turn-{turn}-inc-{inc}")
                                        }]
                                    }],
                                    "usage": {"input_tokens": 5, "output_tokens": 5, "total_tokens": 10}
                                }
                            });
                            write_ws_server_frame(&mut sock, 0x1, delta.to_string().as_bytes())
                                .await;
                            write_ws_server_frame(&mut sock, 0x1, done.to_string().as_bytes())
                                .await;
                        }
                        0x8 => break,
                        _ => {}
                    }
                }
            });
        }
    });
    format!("http://{addr}/v1")
}

async fn spawn_http_only_responses_upstream() -> String {
    let app = Router::new().route(
        "/v1/responses",
        post(|Json(body): Json<Value>| async move {
            let model = body.get("model").and_then(Value::as_str).unwrap_or("gpt-5");
            let payload = json!({
                "id": "resp_http_fallback_1",
                "object": "response",
                "status": "completed",
                "model": model,
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "served-via-http-fallback"}]
                }],
                "usage": {"input_tokens": 4, "output_tokens": 4, "total_tokens": 8}
            });
            (StatusCode::OK, Json(payload)).into_response()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

#[tokio::test]
async fn test_responses_ws_pool_reuse_incremental_and_sse_streaming() {
    let ws_base = spawn_mock_responses_ws_upstream().await;
    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-ws-key".to_string();
    cfg.responses_ws = ResponsesWsConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.providers.insert(
        "p_ws".to_string(),
        ProviderConfig {
            base_url: ws_base.clone(),
            responses_url: Some(format!("{ws_base}/responses")),
            default_model: "gpt-5".to_string(),
            models: vec!["gpt-5".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("p_ws", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "secret-1", 100, 100_000));
    state.register_pool("p_ws", pool);
    let app = create_app(state);

    // 1. First JSON request opens a fresh WS connection
    let req1 = Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-ws-key")
        .body(Body::from(
            json!({"model": "gpt-5", "instructions": "Be brief", "input": "hello"}).to_string(),
        ))
        .unwrap();
    let r1 = app.clone().oneshot(req1).await.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r1.headers().get("x-pony-transport").unwrap(), "websocket");
    assert_eq!(r1.headers().get("x-pony-ws-reused").unwrap(), "false");
    assert_eq!(r1.headers().get("x-pony-ws-incremental").unwrap(), "false");
    let b1: Value =
        serde_json::from_slice(&axum::body::to_bytes(r1.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(b1["id"], "resp_srv_1");

    // 2. Follow-up JSON request with `previous_response_id` reuses pooled WS + incremental delta!
    let req2 = Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-ws-key")
        .body(Body::from(
            json!({
                "model": "gpt-5",
                "previous_response_id": "resp_srv_1",
                "instructions": "Be brief",
                "input": "continue"
            })
            .to_string(),
        ))
        .unwrap();
    let r2 = app.clone().oneshot(req2).await.unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(r2.headers().get("x-pony-transport").unwrap(), "websocket");
    assert_eq!(r2.headers().get("x-pony-ws-reused").unwrap(), "true");
    assert_eq!(r2.headers().get("x-pony-ws-incremental").unwrap(), "true");
    let b2: Value =
        serde_json::from_slice(&axum::body::to_bytes(r2.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(
        b2["output"][0]["content"][0]["text"],
        "ws-turn-2-inc-true"
    );

    // 3. Streaming SSE request over the same pooled WS connection!
    let req3 = Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-ws-key")
        .body(Body::from(
            json!({
                "model": "gpt-5",
                "previous_response_id": "resp_srv_2",
                "stream": true,
                "input": "stream it"
            })
            .to_string(),
        ))
        .unwrap();
    let r3 = app.clone().oneshot(req3).await.unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    assert_eq!(r3.headers().get("x-pony-transport").unwrap(), "websocket");
    assert_eq!(r3.headers().get("x-pony-ws-reused").unwrap(), "true");
    assert_eq!(r3.headers().get("x-pony-ws-incremental").unwrap(), "true");
    let sse = String::from_utf8(
        axum::body::to_bytes(r3.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sse.contains("event: response.output_text.delta"));
    assert!(sse.contains("ws-turn-3-inc-true"));
    assert!(sse.contains("event: response.completed"));
}

#[tokio::test]
async fn test_responses_ws_seamless_fallback_to_http() {
    let http_base = spawn_http_only_responses_upstream().await;
    let mut cfg = GatewayConfig::default();
    cfg.api_key = "gw-ws-key".to_string();
    cfg.responses_ws = ResponsesWsConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.providers.insert(
        "p_http".to_string(),
        ProviderConfig {
            base_url: http_base.clone(),
            responses_url: Some(format!("{http_base}/responses")),
            default_model: "gpt-5".to_string(),
            models: vec!["gpt-5".to_string()],
            ..Default::default()
        },
    );

    let state = Arc::new(AppState::new(cfg));
    let pool = Arc::new(KeyPool::new("p_http", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "secret-1", 100, 100_000));
    state.register_pool("p_http", pool);
    let app = create_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer gw-ws-key")
        .body(Body::from(
            json!({"model": "gpt-5", "input": "fallback test"}).to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // Fallback served by HTTP, not WebSocket
    assert!(resp.headers().get("x-pony-transport").is_none());
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        "served-via-http-fallback"
    );
}
