//! Integration and adversarial security tests for the browser-confirmed Skill
//! Authorization Link flow and fine-grained `skill_scopes` enforcement.

use std::net::SocketAddr;
use std::sync::Arc;

use ponyllm_config::{generate_scoped_gateway_key, ConfigFile, KeyScope, UserEntry, UserRole};
use ponyllm_core::password::{generate_salt, hash_password, PBKDF2_ITERATIONS};
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::{create_app, AppState, GatewayConfig};
use reqwest::StatusCode;
use serde_json::json;

const JWT_SECRET: &str = "skill-auth-test-jwt-secret-0123456789abcdef0123456789abcdef";

fn make_user(id: &str, username: &str, password: &str, role: UserRole) -> UserEntry {
    let salt = generate_salt();
    UserEntry {
        id: id.to_string(),
        name: username.to_string(),
        enabled: true,
        allowed_models: None,
        max_tokens: None,
        created_at: 1_700_000_000,
        username: Some(username.to_string()),
        password_hash: Some(hash_password(password, &salt, PBKDF2_ITERATIONS)),
        role,
        token_version: 0,
        must_change_password: false,
    }
}

async fn login(client: &reqwest::Client, base: &str, username: &str, password: &str) -> String {
    let resp = client
        .post(format!("{base}/api/user/login"))
        .json(&json!({"username": username, "password": password}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn skill_auth_link_full_lifecycle_and_least_privilege_enforcement() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let (_adm_key, e_adm) = generate_scoped_gateway_key("sa-adm", KeyScope::Admin);
    let (ro_key, e_ro) = generate_scoped_gateway_key("sa-ro", KeyScope::Readonly);

    let admin_user = make_user("usr-admin", "admin", "AdminStrong#2026!", UserRole::Admin);
    let operator_user = make_user("usr-op", "operator1", "OpStrong#2026!", UserRole::Operator);
    let auditor_user = make_user("usr-aud", "auditor1", "AudStrong#2026!", UserRole::Auditor);
    let regular_user = make_user("usr-bob", "bob", "BobStrong#2026!", UserRole::User);

    let mut cfg_file = ConfigFile::default();
    cfg_file.gateway.bind = "127.0.0.1:0".into();
    cfg_file.gateway.admin_write_enabled = true;
    cfg_file.gateway.admin_session_enabled = true;
    cfg_file.gateway.gateway_keys = vec![e_adm.clone(), e_ro.clone()];
    cfg_file.gateway.users = vec![
        admin_user.clone(),
        operator_user.clone(),
        auditor_user.clone(),
        regular_user.clone(),
    ];
    std::fs::write(&config_path, toml::to_string_pretty(&cfg_file).unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.admin_write_enabled = true;
    gw.admin_session_enabled = true;
    gw.user_tokens_enabled = true;
    gw.jwt_secret = Some(JWT_SECRET.to_string());
    gw.gateway_keys = vec![e_adm, e_ro];
    gw.users = cfg_file.gateway.users.clone();

    let store = Arc::new(FileConfigStore::new(
        config_path.to_string_lossy().to_string(),
    ));
    let state = Arc::new(AppState::new(gw).with_config_store(store));

    let app = create_app(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Regression: GET /api/admin/aggregate-models must be classified as AdminRead
    let ro_resp = client
        .get(format!("{base}/api/admin/aggregate-models"))
        .bearer_auth(&ro_key)
        .send()
        .await
        .unwrap();
    assert_eq!(ro_resp.status(), StatusCode::OK);

    let admin_jwt = login(&client, &base, "admin", "AdminStrong#2026!").await;
    let op_jwt = login(&client, &base, "operator1", "OpStrong#2026!").await;
    let aud_jwt = login(&client, &base, "auditor1", "AudStrong#2026!").await;
    let bob_jwt = login(&client, &base, "bob", "BobStrong#2026!").await;

    // Auditor can also read aggregate-models now
    let aud_agg = client
        .get(format!("{base}/api/admin/aggregate-models"))
        .bearer_auth(&aud_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(aud_agg.status(), StatusCode::OK);

    // 1. Skill starts authorization session (unauthenticated)
    let start_resp = client
        .post(format!("{base}/api/skill-auth/sessions"))
        .json(&json!({
            "skill_name": "ponyllm-gateway-ops",
            "scopes": ["aggregate_models:write", "providers:write", "models:write"],
            "ttl_secs": 3600
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::CREATED);
    assert_eq!(
        start_resp.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let start_body: serde_json::Value = start_resp.json().await.unwrap();
    let session_id = start_body["session_id"].as_str().unwrap().to_string();
    let poll_secret = start_body["poll_secret"].as_str().unwrap().to_string();
    assert_eq!(
        start_body["auth_path"].as_str().unwrap(),
        format!("/skill-auth?session={session_id}")
    );

    // 2. Poll with wrong secret -> 401; poll with right secret while pending -> 200 pending
    let bad_poll = client
        .post(format!("{base}/api/skill-auth/sessions/{session_id}/poll"))
        .json(&json!({"poll_secret": "wrong-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_poll.status(), StatusCode::UNAUTHORIZED);

    let pending_poll = client
        .post(format!("{base}/api/skill-auth/sessions/{session_id}/poll"))
        .json(&json!({"poll_secret": poll_secret}))
        .send()
        .await
        .unwrap();
    assert_eq!(pending_poll.status(), StatusCode::OK);
    let pending_body: serde_json::Value = pending_poll.json().await.unwrap();
    assert_eq!(pending_body["status"], "pending");

    // 3. Non-privileged roles cannot inspect or approve
    for non_admin_jwt in [&op_jwt, &aud_jwt, &bob_jwt] {
        let g = client
            .get(format!("{base}/api/skill-auth/sessions/{session_id}"))
            .bearer_auth(non_admin_jwt)
            .send()
            .await
            .unwrap();
        assert_eq!(g.status(), StatusCode::FORBIDDEN);

        let a = client
            .post(format!("{base}/api/skill-auth/sessions/{session_id}/approve"))
            .bearer_auth(non_admin_jwt)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(a.status(), StatusCode::FORBIDDEN);
    }

    // 4. Admin inspects session (no poll_secret leaked)
    let inspect_resp = client
        .get(format!("{base}/api/skill-auth/sessions/{session_id}"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(inspect_resp.status(), StatusCode::OK);
    let inspect_body: serde_json::Value = inspect_resp.json().await.unwrap();
    assert_eq!(inspect_body["skill_name"], "ponyllm-gateway-ops");
    assert_eq!(inspect_body["status"], "pending");
    assert!(inspect_body.get("poll_secret").is_none());

    // Admin cannot escalate beyond requested scopes
    let bad_approve = client
        .post(format!("{base}/api/skill-auth/sessions/{session_id}/approve"))
        .bearer_auth(&admin_jwt)
        .json(&json!({"scopes": ["provider_keys:write"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_approve.status(), StatusCode::BAD_REQUEST);

    // 5. Admin approves session
    let approve_resp = client
        .post(format!("{base}/api/skill-auth/sessions/{session_id}/approve"))
        .bearer_auth(&admin_jwt)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(approve_resp.status(), StatusCode::OK);
    let approve_body: serde_json::Value = approve_resp.json().await.unwrap();
    assert_eq!(approve_body["status"], "approved");
    assert!(approve_body.get("api_key").is_none()); // never leaked to browser

    // 6. Skill claims token once; second claim returns 410 Gone
    let claim_resp = client
        .post(format!("{base}/api/skill-auth/sessions/{session_id}/poll"))
        .json(&json!({"poll_secret": poll_secret}))
        .send()
        .await
        .unwrap();
    assert_eq!(claim_resp.status(), StatusCode::OK);
    assert_eq!(
        claim_resp.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let claim_body: serde_json::Value = claim_resp.json().await.unwrap();
    assert_eq!(claim_body["status"], "approved");
    let skill_key = claim_body["api_key"].as_str().unwrap().to_string();
    assert!(skill_key.starts_with("sk-pony-admin-"));

    let second_claim = client
        .post(format!("{base}/api/skill-auth/sessions/{session_id}/poll"))
        .json(&json!({"poll_secret": poll_secret}))
        .send()
        .await
        .unwrap();
    assert_eq!(second_claim.status(), StatusCode::GONE);

    // 7. Skill key CAN add provider, add model, and manage aggregate model groups
    let overview: serde_json::Value = client
        .get(format!("{base}/api/admin/overview"))
        .bearer_auth(&skill_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut ver = overview["config_version"].as_u64().unwrap();

    // Add provider
    let add_prov = client
        .post(format!("{base}/api/admin/providers"))
        .bearer_auth(&skill_key)
        .header("If-Match", ver.to_string())
        .json(&json!({
            "name": "acme-llm",
            "base_url": "https://api.acme.example/v1",
            "default_model": "acme-chat-1",
            "default_protocol": "chat"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_prov.status(), StatusCode::CREATED);
    ver += 1;

    // Add model
    let add_mod = client
        .post(format!("{base}/api/admin/models"))
        .bearer_auth(&skill_key)
        .header("If-Match", ver.to_string())
        .json(&json!({
            "provider": "acme-llm",
            "name": "acme-chat-2",
            "tier": "S",
            "context_window": "128K",
            "max_output": "16K",
            "protocol": "chat",
            "pricing_mode": "uniform"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_mod.status(), StatusCode::CREATED);
    ver += 1;

    // Add & reorder aggregate model group
    let put_agg = client
        .put(format!("{base}/api/admin/aggregate-models"))
        .bearer_auth(&skill_key)
        .header("If-Match", ver.to_string())
        .json(&json!({
            "aggregate_models": [
                {
                    "name": "smart-free",
                    "chain": ["acme-llm/acme-chat-1", "acme-llm/acme-chat-2"],
                    "cooldown_secs": 90
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_agg.status(), StatusCode::OK);
    let agg_body: serde_json::Value = put_agg.json().await.unwrap();
    assert_eq!(agg_body["aggregate_models"][0]["name"], "smart-free");
    assert_eq!(
        agg_body["aggregate_models"][0]["chain"],
        json!(["acme-llm/acme-chat-1", "acme-llm/acme-chat-2"])
    );

    // 8. Least-privilege enforcement: skill key MUST be denied (403) on sensitive & destructive routes
    let forbidden_checks = vec![
        client.get(format!("{base}/api/admin/users")),
        client.get(format!("{base}/api/admin/gateway-keys")),
        client.post(format!("{base}/api/admin/auth/rotate")),
        client.post(format!("{base}/api/admin/keys")).json(&json!({
            "provider": "acme-llm",
            "id": "k1",
            "api_key": "sk-upstream"
        })),
        client.delete(format!("{base}/api/admin/providers/acme-llm")),
        client.delete(format!("{base}/api/admin/models/acme-chat-2")),
        client.post(format!("{base}/api/admin/session")),
    ];
    for req in forbidden_checks {
        let resp = req.bearer_auth(&skill_key).send().await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "skill key must be forbidden on out-of-scope route"
        );
    }

    // Skill key CANNOT approve another skill session (anti-escalation)
    let s2: serde_json::Value = client
        .post(format!("{base}/api/skill-auth/sessions"))
        .json(&json!({
            "skill_name": "second-skill",
            "scopes": ["provider_keys:write"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s2_id = s2["session_id"].as_str().unwrap();
    let s2_secret = s2["poll_secret"].as_str().unwrap();

    let self_approve = client
        .post(format!("{base}/api/skill-auth/sessions/{s2_id}/approve"))
        .bearer_auth(&skill_key)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(self_approve.status(), StatusCode::FORBIDDEN);

    // 9. Admin denies second session -> poll reports denied
    let deny_resp = client
        .post(format!("{base}/api/skill-auth/sessions/{s2_id}/deny"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(deny_resp.status(), StatusCode::OK);

    let denied_poll: serde_json::Value = client
        .post(format!("{base}/api/skill-auth/sessions/{s2_id}/poll"))
        .json(&json!({"poll_secret": s2_secret}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(denied_poll["status"], "denied");

    // 10. Percent-encoded path traversal probe must be rejected (403)
    let pct_probe = client
        .put(format!("{base}/api/admin/providers/acme%2Fevil"))
        .bearer_auth(&skill_key)
        .json(&json!({"base_url": "https://evil.example"}))
        .send()
        .await
        .unwrap();
    assert_eq!(pct_probe.status(), StatusCode::FORBIDDEN);

    // 11. Cookie-authenticated POST /approve requires X-Requested-With CSRF header
    let s3: serde_json::Value = client
        .post(format!("{base}/api/skill-auth/sessions"))
        .json(&json!({
            "skill_name": "csrf-check-skill",
            "scopes": ["aggregate_models:read"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s3_id = s3["session_id"].as_str().unwrap();

    let cookie_no_csrf = client
        .post(format!("{base}/api/skill-auth/sessions/{s3_id}/approve"))
        .header("Cookie", format!("ponyllm_jwt={admin_jwt}"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(cookie_no_csrf.status(), StatusCode::FORBIDDEN);

    let cookie_with_csrf = client
        .post(format!("{base}/api/skill-auth/sessions/{s3_id}/approve"))
        .header("Cookie", format!("ponyllm_jwt={admin_jwt}"))
        .header("X-Requested-With", "ponyllm-console")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(cookie_with_csrf.status(), StatusCode::OK);

    // 12. Per-IP cap (8 pending sessions) prevents global pool exhaustion (429)
    let mut created_ids = Vec::new();
    for i in 0..8 {
        let r = client
            .post(format!("{base}/api/skill-auth/sessions"))
            .json(&json!({
                "skill_name": format!("flood-skill-{i}"),
                "scopes": ["aggregate_models:read"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let b: serde_json::Value = r.json().await.unwrap();
        created_ids.push(b["session_id"].as_str().unwrap().to_string());
    }
    let ninth = client
        .post(format!("{base}/api/skill-auth/sessions"))
        .json(&json!({
            "skill_name": "flood-skill-overflow",
            "scopes": ["aggregate_models:read"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ninth.status(), StatusCode::TOO_MANY_REQUESTS);

    // 13. Admin IP allowlist fence rejects GET/approve/deny with 404 when IP is disallowed
    {
        let mut fence = state.admin_ip_allowlist.write();
        *fence = Some(vec!["198.51.100.0/24".parse().unwrap()]);
    }
    let fenced_id = &created_ids[0];
    let fenced_get = client
        .get(format!("{base}/api/skill-auth/sessions/{fenced_id}"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(fenced_get.status(), StatusCode::NOT_FOUND);
    let fenced_approve = client
        .post(format!("{base}/api/skill-auth/sessions/{fenced_id}/approve"))
        .bearer_auth(&admin_jwt)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(fenced_approve.status(), StatusCode::NOT_FOUND);
}
