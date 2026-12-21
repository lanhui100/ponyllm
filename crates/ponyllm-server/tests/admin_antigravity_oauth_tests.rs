//! Tests for Antigravity OAuth API in Admin routes (/api/admin/oauth/antigravity/*)

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use ponyllm_config::ConfigFile;
use ponyllm_core::pool::UpstreamProtocol;
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::{create_app, AppState, GatewayConfig};
use reqwest::StatusCode;
use tempfile::TempDir;

struct OAuthHarness {
    pub addr: SocketAddr,
    pub state: Arc<AppState>,
    pub _temp_dir: TempDir,
    pub config_path: String,
    pub api_key: String,
}

impl OAuthHarness {
    async fn new(admin_write_enabled: bool) -> Self {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("ponyllm.toml");
        let api_key = "admin-secret-token".to_string();

        let mut config_file = ConfigFile::default();
        config_file.gateway.bind = "127.0.0.1:8080".to_string();
        config_file.gateway.api_key = api_key.clone();
        config_file.gateway.web_enabled = true;
        config_file.gateway.admin_write_enabled = admin_write_enabled;
        config_file.config_version = 0;

        config_file
            .save_to_path(config_path.to_str().unwrap())
            .unwrap();

        let mut gw_config = GatewayConfig::default();
        gw_config.bind_addr = "127.0.0.1:8080".to_string();
        gw_config.api_key = api_key.clone();
        gw_config.web_enabled = true;
        gw_config.admin_write_enabled = admin_write_enabled;

        let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
        let state = Arc::new(AppState::new(gw_config).with_config_store(store));

        let app = create_app(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        Self {
            addr,
            state,
            _temp_dir: temp_dir,
            config_path: config_path.to_str().unwrap().to_string(),
            api_key,
        }
    }
}

#[tokio::test]
async fn test_antigravity_auth_url_endpoint() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/auth-url",
            harness.addr
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json: serde_json::Value = resp.json().await.unwrap();

    assert!(json.get("auth_url").is_some());
    let auth_url = json["auth_url"].as_str().unwrap();
    assert!(auth_url.contains("accounts.google.com"));
    assert!(auth_url.contains("access_type=offline"));
    assert!(auth_url.contains("prompt=consent%20select_account"));

    let redirect_uri = json["redirect_uri"].as_str().unwrap();
    assert!(redirect_uri.contains("/oauth2callback"));
    assert!(json.get("state").is_some());
}

#[tokio::test]
async fn test_antigravity_auth_url_respects_write_gate() {
    // auth-url seeds the pending OAuth map: a read-only deployment must
    // refuse it with the same 404 admin_write_disabled as authorize.
    let harness = OAuthHarness::new(false).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/auth-url",
            harness.addr
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "admin_write_disabled");
}

#[tokio::test]
async fn test_antigravity_auth_url_rejects_public_redirect_uri() {
    // Google's official Antigravity OAuth client only registers loopback
    // redirect URIs: a public console origin must be refused server-side
    // with an actionable message instead of a Google redirect_uri_mismatch.
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/auth-url?redirect_uri=https%3A%2F%2Ftokens.ponyjob.top%2Foauth2callback",
            harness.addr
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "invalid_redirect_uri");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("localhost"));
}

#[tokio::test]
async fn test_antigravity_authorize_rejects_public_redirect_uri() {
    // Same whitelist on the authorize side: a pasted callback URL or payload
    // redirect_uri pointing at a public domain must be refused before any
    // code exchange (no upstream call happens here).
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!(
            "http://{}/api/admin/oauth/antigravity/authorize",
            harness.addr
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .json(&serde_json::json!({
            "code_or_url": "4/0A-mock-code",
            "redirect_uri": "https://tokens.ponyjob.top/oauth2callback",
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "invalid_redirect_uri");
}

#[tokio::test]
async fn test_antigravity_auth_url_rejects_open_redirect_subdomain_and_schemes() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let malicious_uris = [
        "http://localhost.evil.com/oauth2callback",
        "javascript:alert(1)",
        "data:text/html,evil",
        "http://attacker.com#localhost/oauth2callback",
        "http://0x7f000001:51121/oauth2callback",
        "http://0177.0.0.1:51121/oauth2callback",
        "http://2130706433:51121/oauth2callback",
        "http://127.0.0.1%2f@evil.com/oauth2callback",
    ];

    for bad_uri in malicious_uris {
        let resp = client
            .get(format!(
                "http://{}/api/admin/oauth/antigravity/auth-url",
                harness.addr
            ))
            .query(&[("redirect_uri", bad_uri)])
            .header("Authorization", format!("Bearer {}", harness.api_key))
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], "invalid_redirect_uri");
    }
}

#[tokio::test]
async fn test_antigravity_authorize_invalid_input() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    // 1. Missing / empty code
    let resp = client
        .post(format!(
            "http://{}/api/admin/oauth/antigravity/authorize",
            harness.addr
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .json(&serde_json::json!({
            "code_or_url": "   "
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2. Readonly mode gate
    let ro_harness = OAuthHarness::new(false).await;
    let ro_resp = client
        .post(format!(
            "http://{}/api/admin/oauth/antigravity/authorize",
            ro_harness.addr
        ))
        .header("Authorization", format!("Bearer {}", ro_harness.api_key))
        .json(&serde_json::json!({
            "code_or_url": "mock-code"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(ro_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_antigravity_authorize_success_and_hot_load() {
    // 1. Mock Google OAuth Token server
    let mock_oauth = axum::Router::new().route(
        "/token",
        axum::routing::post(|body: axum::extract::Form<HashMap<String, String>>| async move {
            let map = body.0;
            assert_eq!(map.get("grant_type").map(String::as_str), Some("authorization_code"));
            assert_eq!(map.get("code").map(String::as_str), Some("4/0A-mock-success-auth-code"));

            // Payload with dummy email JWT
            // Header: {"alg":"none","typ":"JWT"} -> eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0
            // Claims: {"email":"antigravity-user@example.com"} -> eyJlbWFpbCI6ImFudGlncmF2aXR5LXVzZXJAZXhhbXBsZS5jb20ifQ
            let mock_id_token = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJlbWFpbCI6ImFudGlncmF2aXR5LXVzZXJAZXhhbXBsZS5jb20ifQ.";

            axum::Json(serde_json::json!({
                "access_token": "mock-access-token-12345",
                "refresh_token": "1//0mock-refresh-token-xyz987",
                "expires_in": 3600,
                "token_type": "Bearer",
                "id_token": mock_id_token,
            }))
        }),
    );
    let oauth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oauth_port = oauth_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(oauth_listener, mock_oauth).await.unwrap();
    });

    std::env::set_var(
        "ANTIGRAVITY_OAUTH_TOKEN_URL_OVERRIDE",
        format!("http://127.0.0.1:{}/token", oauth_port),
    );

    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    // 2. Submit authorization with redirected URL
    let resp = client
        .post(format!("http://{}/api/admin/oauth/antigravity/authorize", harness.addr))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .json(&serde_json::json!({
            "code_or_url": "http://localhost:51121/oauth2callback?code=4%2F0A-mock-success-auth-code&state=xyz",
            "provider": "antigravity",
            "priority": 1,
            "weight": 20
        }))
        .send()
        .await
        .unwrap();

    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "Response error: {}", text);
    let auth_res: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(auth_res["provider"], "antigravity");
    assert_eq!(auth_res["id"], "ag-antigravity-user@example.com");
    assert_eq!(auth_res["email"], "antigravity-user@example.com");

    // 3. Verify on disk config
    let reloaded = ConfigFile::load_or_default(Some(&harness.config_path)).unwrap();
    let agy_provider = reloaded
        .providers
        .get("antigravity")
        .expect("antigravity provider created");
    assert_eq!(
        agy_provider.default_protocol,
        Some(UpstreamProtocol::Antigravity)
    );
    let key = agy_provider
        .keys
        .iter()
        .find(|k| k.id == "ag-antigravity-user@example.com")
        .expect("key exists");
    assert_eq!(key.api_key, "1//0mock-refresh-token-xyz987");
    assert_eq!(key.priority, 1);
    assert_eq!(key.weight, 20);

    // 4. Verify pool registered in memory
    assert!(harness.state.pools.read().contains_key("antigravity"));

    std::env::remove_var("ANTIGRAVITY_OAUTH_TOKEN_URL_OVERRIDE");
}

#[tokio::test]
async fn test_oauth2_callback_exempt_and_pending_flow() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    // 1. First get auth-url to generate and register a pending state
    let auth_url_resp = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/auth-url",
            harness.addr
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_url_resp.status(), StatusCode::OK);
    let auth_json: serde_json::Value = auth_url_resp.json().await.unwrap();
    let state_key = auth_json["state"].as_str().unwrap();

    // 2. Poll pending before callback -> ready: false
    let poll_resp = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/pending?state={}",
            harness.addr, state_key
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();
    assert_eq!(poll_resp.status(), StatusCode::OK);
    let poll_json: serde_json::Value = poll_resp.json().await.unwrap();
    assert_eq!(poll_json["ready"], false);
    assert!(poll_json.get("code").is_none());

    // 3. Request /oauth2callback WITHOUT Authorization header (exempt from auth)
    let callback_resp = client
        .get(format!(
            "http://{}/oauth2callback?code=test-callback-code-999&state={}",
            harness.addr, state_key
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(callback_resp.status(), StatusCode::OK);
    let content_type = callback_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(content_type.contains("text/html"));
    let html_body = callback_resp.text().await.unwrap();
    assert!(html_body.contains("Google 授权成功"));
    assert!(html_body.contains("test-callback-code-999"));
    assert!(html_body.contains("postMessage"));

    // 4. Poll pending after callback -> ready: true, code received!
    let poll_resp2 = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/pending?state={}",
            harness.addr, state_key
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();
    assert_eq!(poll_resp2.status(), StatusCode::OK);
    let poll_json2: serde_json::Value = poll_resp2.json().await.unwrap();
    assert_eq!(poll_json2["ready"], true);
    assert_eq!(poll_json2["code"], "test-callback-code-999");
}

#[tokio::test]
async fn test_oauth2_callback_google_error_propagation() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let state_key = "test-error-state-123";
    // Pre-insert pending state
    {
        let mut map = harness.state.pending_antigravity_oauth.write();
        map.insert(
            state_key.to_string(),
            ponyllm_server::state::PendingAntigravityOAuth {
                created_at: std::time::Instant::now(),
                code: None,
                error: None,
                redirect_uri: Some("http://localhost:8080/oauth2callback".to_string()),
                consumed: false,
            },
        );
    }

    // Hit /oauth2callback with error
    let resp = client
        .get(format!(
            "http://{}/oauth2callback?error=access_denied&error_description=User+declined+permission&state={}",
            harness.addr, state_key
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let html_body = resp.text().await.unwrap();
    assert!(html_body.contains("Google 授权失败"));
    assert!(html_body.contains("User declined permission"));

    // Poll pending
    let poll_resp = client
        .get(format!(
            "http://{}/api/admin/oauth/antigravity/pending?state={}",
            harness.addr, state_key
        ))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();
    let poll_json: serde_json::Value = poll_resp.json().await.unwrap();
    assert_eq!(poll_json["ready"], true);
    assert_eq!(poll_json["error"], "User declined permission");
}

#[tokio::test]
async fn test_proxy_status_endpoint() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("http://{}/api/admin/proxy/status", harness.addr))
        .header("Authorization", format!("Bearer {}", harness.api_key))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert!(json.get("available").is_some());
    assert!(json.get("proxy_type").is_some());
    assert!(json.get("description").is_some());
    assert!(json.get("hint").is_some());
}

#[tokio::test]
async fn test_oauth2_callback_xss_prevention_and_security_headers() {
    let harness = OAuthHarness::new(true).await;
    let client = reqwest::Client::new();

    let state_key = "test-xss-state-456";
    {
        let mut map = harness.state.pending_antigravity_oauth.write();
        map.insert(
            state_key.to_string(),
            ponyllm_server::state::PendingAntigravityOAuth {
                created_at: std::time::Instant::now(),
                code: None,
                error: None,
                redirect_uri: Some("http://127.0.0.1:8080/oauth2callback".to_string()),
                consumed: false,
            },
        );
    }

    let malicious_payload = "<script>alert('XSS')</script><img src=x onerror=alert(1)>\"hello\"";
    let resp = client
        .get(format!("http://{}/oauth2callback", harness.addr))
        .query(&[
            ("error", "access_denied"),
            ("error_description", malicious_payload),
            ("state", state_key),
        ])
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    // 1. Verify Security Headers
    let headers = resp.headers();
    let csp = headers
        .get("content-security-policy")
        .expect("CSP header present")
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'none'"));
    assert!(csp.contains("frame-ancestors 'none'"));

    let x_frame = headers
        .get("x-frame-options")
        .expect("X-Frame-Options present")
        .to_str()
        .unwrap();
    assert_eq!(x_frame, "DENY");

    let x_content = headers
        .get("x-content-type-options")
        .expect("X-Content-Type-Options present")
        .to_str()
        .unwrap();
    assert_eq!(x_content, "nosniff");

    // 2. Verify HTML escaping (No raw unescaped script tag in DOM)
    let body = resp.text().await.unwrap();
    assert!(!body.contains("<script>alert('XSS')</script>"));
    assert!(body.contains("&lt;script&gt;alert"));
    assert!(body.contains("&lt;img src=x onerror=alert(1)&gt;"));

    // 3. Verify TargetOrigin is strictly http://127.0.0.1:8080 (not wildcard '*')
    assert!(!body.contains("postMessage(payload, '*')"));
    assert!(body.contains("http://127.0.0.1:8080"));
}

#[tokio::test]
async fn test_antigravity_keepalive_cycle_execution() {
    let harness = OAuthHarness::new(true).await;

    // Add an Antigravity key pool (with custom provider name to verify P1 fix)
    let pool = Arc::new(ponyllm_core::pool::KeyPool::new(
        "custom-code-assist",
        ponyllm_core::pool::RoutingStrategy::RoundRobin,
    ));

    let cred = ponyllm_core::pool::AntigravityCredential {
        access_token: Some("mock-access-token".to_string()),
        refresh_token: "1//mock-refresh-token-keepalive".to_string(),
        client_id: "test-client".to_string(),
        client_secret: "test-secret".to_string(),
        project_id: "test-project".to_string(),
        expiry: None,
    };
    let mgr = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
        "ag-test-keepalive",
        cred,
        reqwest::Client::new(),
    ));
    pool.add_key(ponyllm_core::pool::ApiKeyEntry::new_antigravity(
        "ag-test-keepalive",
        mgr,
        1,
        1,
    ));
    harness.state.register_pool("custom-code-assist", pool);

    // Run keepalive cycle directly
    harness.state.perform_antigravity_keepalive_cycle().await;

    // Verify key remains in pool and is not corrupted
    let ag_pool = harness
        .state
        .get_pool("custom-code-assist")
        .expect("custom pool exists");
    assert_eq!(ag_pool.total_key_count(), 1);
}

#[tokio::test]
async fn test_antigravity_keepalive_invalid_grant_circuit_breaker() {
    let harness = OAuthHarness::new(true).await;

    let pool = Arc::new(ponyllm_core::pool::KeyPool::new(
        "antigravity",
        ponyllm_core::pool::RoutingStrategy::RoundRobin,
    ));

    let cred = ponyllm_core::pool::AntigravityCredential {
        access_token: None,
        refresh_token: "1//burned-refresh-token".to_string(),
        client_id: "test-client".to_string(),
        client_secret: "test-secret".to_string(),
        project_id: "test-project".to_string(),
        expiry: None,
    };
    let mgr = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
        "ag-burned-key",
        cred,
        reqwest::Client::new(),
    ));
    pool.add_key(ponyllm_core::pool::ApiKeyEntry::new_antigravity(
        "ag-burned-key",
        mgr,
        1,
        1,
    ));
    harness.state.register_pool("antigravity", pool.clone());

    // Trigger key error with AuthInvalid
    pool.record_error("ag-burned-key", ponyllm_core::pool::PoolErrorType::AuthInvalid {
        reason: Some("OAuth refresh rejected (400 Bad Request): invalid_grant - Token has been expired or revoked.".to_string()),
    });
    assert_eq!(
        pool.get_key_status("ag-burned-key"),
        Some(ponyllm_core::pool::KeyState::Disabled)
    );
    assert_eq!(
        pool.key_disabled_reason("ag-burned-key"),
        Some("OAuth refresh rejected (400 Bad Request): invalid_grant - Token has been expired or revoked.".to_string())
    );
}

#[tokio::test]
async fn test_admin_test_key_lock_busy_returns_429() {
    let harness = OAuthHarness::new(true).await;
    let pool = Arc::new(ponyllm_core::pool::KeyPool::new(
        "antigravity",
        ponyllm_core::pool::RoutingStrategy::Priority,
    ));
    let cred = ponyllm_core::pool::AntigravityCredential {
        access_token: None,
        refresh_token: "test-rf".to_string(),
        client_id: "test-id".to_string(),
        client_secret: "test-secret".to_string(),
        project_id: "test-project".to_string(),
        expiry: None,
    };
    let mgr = Arc::new(ponyllm_core::pool::AntigravityTokenManager::new(
        "ag-lock-busy-key",
        cred,
        reqwest::Client::new(),
    ));

    #[derive(Debug)]
    struct AlwaysSkipGate;
    impl ponyllm_core::pool::refresh_gate::RefreshGateGuard for AlwaysSkipGate {}
    #[async_trait::async_trait]
    impl ponyllm_core::pool::refresh_gate::RefreshGate for AlwaysSkipGate {
        async fn try_acquire(
            &self,
            _key_id: &str,
        ) -> Result<
            Option<Box<dyn ponyllm_core::pool::refresh_gate::RefreshGateGuard + Send + Sync>>,
            ponyllm_core::pool::refresh_gate::RefreshGateError,
        > {
            Ok(None)
        }
    }
    mgr.set_refresh_gate(Some(Arc::new(AlwaysSkipGate)));

    pool.add_key(ponyllm_core::pool::ApiKeyEntry::new_antigravity(
        "ag-lock-busy-key",
        mgr,
        1,
        1,
    ));
    harness.state.register_pool("antigravity", pool);

    if let Some(store) = &harness.state.config_store {
        let (mut file, ver) = store.load().await.unwrap();
        let p_sec = ponyllm_config::ProviderSection {
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),

            rate_limits: None,
            base_url: "https://daily-cloudcode-pa.googleapis.com".to_string(),
            default_model: "claude-sonnet-4-6".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: ponyllm_core::BillingMode::Metered,
            input_price: 0.0,
            cached_price: 0.0,
            output_price: 0.0,
            models: vec!["claude-sonnet-4-6".to_string()],
            model_configs: Vec::new(),
            keys: vec![ponyllm_config::KeySection::new(
                "ag-lock-busy-key",
                "1//dummy_rf",
                1,
                1,
            )],
            default_protocol: Some(ponyllm_core::UpstreamProtocol::Antigravity),
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            retry_policy: Default::default(),
            spend_caps: Vec::new(),
            fallback_base_urls: Vec::new(),
            off_until: None,
            ..Default::default()
        };
        file.providers.insert("antigravity".to_string(), p_sec);
        store.save(&file, &ver).await.unwrap();
    }

    let app = ponyllm_server::create_app(harness.state.clone());
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/admin/keys/ag-lock-busy-key/test")
        .header("authorization", "Bearer admin-secret-token")
        .body(axum::body::Body::empty())
        .unwrap();

    let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val.get("success").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(val.get("http_status").and_then(|v| v.as_u64()), Some(429));
    assert_eq!(
        val.get("error_code").and_then(|v| v.as_str()),
        Some("lock_busy")
    );
}
