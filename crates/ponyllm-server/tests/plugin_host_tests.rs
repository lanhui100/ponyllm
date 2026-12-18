//! Stage 2 integration tests: External Sidecar Plugin Host, SSRF guardrails,
//! SSE data-plane streaming, and `/api/admin/plugins` lifecycle endpoints.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use ponyllm_plugin_sdk::{
    AuthResolveRequest, EgressResolveRequest, InvokeBody, InvokeRequest, PluginError,
    ProviderPlugin,
};
use ponyllm_server::plugin_host::{validate_sidecar_endpoint, ExternalPluginAdapter};
use ponyllm_server::{create_app, AppState, GatewayConfig};
use serde_json::json;
use std::sync::Arc;
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn spawn_mock_sidecar(
    plugin_id: &'static str,
    supports_data_plane: bool,
    shared_secret: Option<&'static str>,
    egress_proxy_url: Option<&'static str>,
) -> String {
    let manifest = json!({
        "id": plugin_id,
        "display_name": format!("Mock {plugin_id}"),
        "version": "0.1.0",
        "api_version": "1.0",
        "kind": "external_sidecar",
        "description": "Test sidecar",
        "capabilities": if supports_data_plane {
            json!(["auth", "quota_probe", "egress_proxy", "model_catalog", "data_plane_invoke"])
        } else {
            json!(["auth", "quota_probe", "egress_proxy", "model_catalog"])
        },
        "default_protocol": "custom-sidecar",
        "supports_data_plane": supports_data_plane,
        "config_fields": [
            {
                "key": "token",
                "title": "Token",
                "field_type": "string",
                "tier": "hot",
                "required": true,
                "secret": true
            }
        ]
    });

    let app = Router::new()
        .route(
            "/v1/manifest",
            get(move |headers: HeaderMap| {
                let m = manifest.clone();
                async move {
                    if let Some(sec) = shared_secret {
                        if headers
                            .get("x-ponyllm-plugin-secret")
                            .and_then(|v| v.to_str().ok())
                            != Some(sec)
                        {
                            return (StatusCode::UNAUTHORIZED, Json(json!({"error":"unauth"})))
                                .into_response();
                        }
                    }
                    (StatusCode::OK, Json(m)).into_response()
                }
            }),
        )
        .route(
            "/v1/health",
            get(|| async {
                Json(json!({
                    "status": "healthy",
                    "checked_at": chrono::Utc::now().to_rfc3339()
                }))
            }),
        )
        .route(
            "/v1/auth/resolve",
            post(|| async {
                Json(json!({
                    "headers": [["Authorization", "Bearer sidecar-resolved-token"]],
                    "account_hint": "sidecar-acct"
                }))
            }),
        )
        .route(
            "/v1/egress/resolve",
            post(move || async move {
                Json(json!({
                    "proxy_url": egress_proxy_url,
                    "extra_headers": []
                }))
            }),
        )
        .route(
            "/v1/invoke",
            post(|| async {
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    "data: {\"chunk\":1}\n\ndata: [DONE]\n\n",
                )
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn sidecar_endpoint_rejects_non_loopback_and_userinfo() {
    assert!(matches!(
        validate_sidecar_endpoint("http://169.254.169.254/latest/meta-data").await,
        Err(PluginError::SecurityRejected(_))
    ));
    assert!(matches!(
        validate_sidecar_endpoint("http://user:pass@127.0.0.1:9100").await,
        Err(PluginError::SecurityRejected(_))
    ));
    assert!(validate_sidecar_endpoint("http://127.0.0.1:9100").await.is_ok());
}

#[tokio::test]
async fn external_adapter_enforces_ssrf_on_egress_and_streams_sse_data_plane() {
    // 1. Sidecar returning a cloud-metadata proxy URL is blocked by egress guard
    let evil_url = spawn_mock_sidecar(
        "evil-egress",
        false,
        None,
        Some("http://169.254.169.254:80"),
    )
    .await;
    let evil_adapter = ExternalPluginAdapter::connect(&evil_url, None)
        .await
        .expect("connect");
    let egress_res = evil_adapter
        .transport()
        .unwrap()
        .resolve_egress(&EgressResolveRequest {
            provider_id: "p".into(),
            account_id: None,
            model: None,
            session_key: None,
            config: json!({}),
        })
        .await;
    assert!(matches!(egress_res, Err(PluginError::SecurityRejected(_))));

    // Control-plane-only sidecar refuses data-plane invoke
    let invoke_refused = evil_adapter
        .transport()
        .unwrap()
        .invoke(InvokeRequest {
            protocol: "chat".into(),
            path: "/v1/chat/completions".into(),
            method: "POST".into(),
            headers: vec![],
            body: json!({}),
            stream: true,
            account_id: None,
            config: json!({}),
        })
        .await;
    assert!(matches!(invoke_refused, Err(PluginError::Unsupported(_))));

    // 2. Data-plane sidecar resolves auth & streams SSE chunks
    let dp_url = spawn_mock_sidecar(
        "dp-sidecar",
        true,
        Some("s3cr3t"),
        Some("http://proxy.example.com:8080"),
    )
    .await;
    let dp_adapter = ExternalPluginAdapter::connect(&dp_url, Some("s3cr3t".into()))
        .await
        .expect("connect dp");

    let cred = dp_adapter
        .auth()
        .unwrap()
        .resolve_credential(&AuthResolveRequest {
            provider_id: "p".into(),
            account_id: "a".into(),
            force_refresh: false,
            secret_material: None,
            config: json!({}),
        })
        .await
        .expect("auth");
    assert_eq!(cred.headers[0].1, "Bearer sidecar-resolved-token");

    let resp = dp_adapter
        .transport()
        .unwrap()
        .invoke(InvokeRequest {
            protocol: "custom-sidecar".into(),
            path: "/v1/chat/completions".into(),
            method: "POST".into(),
            headers: vec![],
            body: json!({"messages":[]}),
            stream: true,
            account_id: None,
            config: json!({}),
        })
        .await
        .expect("invoke");
    assert_eq!(resp.status, 200);
    match resp.body {
        InvokeBody::Stream(mut stream) => {
            let mut collected = Vec::new();
            while let Some(chunk) = stream.next().await {
                collected.extend_from_slice(&chunk.expect("chunk"));
            }
            let text = String::from_utf8(collected).unwrap();
            assert!(text.contains("data: [DONE]"));
        }
        InvokeBody::Buffered(_) => panic!("expected SSE stream body"),
    }
}

#[tokio::test]
async fn admin_plugins_api_full_lifecycle_and_builtin_protection() {
    let mut cfg = GatewayConfig::default();
    cfg.admin_write_enabled = true;
    cfg.api_key = "test-admin-secret".to_string();
    cfg.web_enabled = false;
    let state = Arc::new(AppState::new(cfg));
    let app = create_app(state);

    // 0. Unauthenticated request is rejected with 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/admin/plugins")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 1. GET /api/admin/plugins lists the 3 built-ins with tiered schema
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/admin/plugins")
                .header("authorization", "Bearer test-admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["plugins"].as_array().unwrap().len(), 3);

    // 2. POST /api/admin/plugins registers a live mock sidecar
    let sidecar_url = spawn_mock_sidecar("my-sdk", false, Some("tok123"), None).await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/plugins")
                .header("authorization", "Bearer test-admin-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "endpoint": sidecar_url, "shared_secret": "tok123" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // 3. POST /api/admin/plugins/my-sdk/health returns healthy
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/plugins/my-sdk/health")
                .header("authorization", "Bearer test-admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 4. PATCH /api/admin/plugins/my-sdk disables it
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/admin/plugins/my-sdk")
                .header("authorization", "Bearer test-admin-secret")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "enabled": false }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 5. DELETE built-in is forbidden (403)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/admin/plugins/antigravity")
                .header("authorization", "Bearer test-admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 6. DELETE external sidecar succeeds (204)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/admin/plugins/my-sdk")
                .header("authorization", "Bearer test-admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}
