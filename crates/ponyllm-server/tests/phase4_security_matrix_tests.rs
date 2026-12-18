//! Phase 4 comprehensive security matrix tests:
//! - JWT tampering (`alg=none`, role escalation payload mutation, expired, wrong secret)
//! - IDOR isolation between users on `/api/user/tokens/{id}`
//! - Disabled user immediate JWT revocation (`401`)
//! - CSRF boundary: `ponyllm_jwt` cookie rejected on `/api/admin/**` writes
//! - Dual-dimension `(IP, username)` login rate limiting (`429`)
//! - Header spoofing (`x-user-id`, `x-key-id`, `x-resolved-client-ip`) stripped

use std::net::SocketAddr;
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ponyllm_config::{generate_scoped_gateway_key, ConfigFile, KeyScope, UserEntry, UserRole};
use ponyllm_core::jwt::{sign, Claims};
use ponyllm_core::password::{generate_salt, hash_password, PBKDF2_ITERATIONS};
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::{create_app, AppState, GatewayConfig};
use reqwest::StatusCode;
use serde_json::json;

const JWT_SECRET: &str = "phase4-test-jwt-secret-0123456789abcdef0123456789abcdef";

fn make_user(id: &str, username: &str, password: &str, role: UserRole, enabled: bool) -> UserEntry {
    let salt = generate_salt();
    UserEntry {
        id: id.to_string(),
        name: username.to_string(),
        enabled,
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

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[test]
fn dual_dimension_rate_limiter_key_isolation() {
    use ponyllm_server::auth_ratelimit::AuthRateLimiter;
    let rl = AuthRateLimiter::new(60, 3, 900);
    let ip: std::net::IpAddr = "203.0.113.10".parse().unwrap();

    rl.record_failure_key(ip, "login:alice");
    rl.record_failure_key(ip, "login:alice");
    assert_eq!(rl.check_key(ip, "login:alice"), Ok(()));
    rl.record_failure_key(ip, "login:alice");
    assert_eq!(rl.check_key(ip, "login:alice"), Err(()));
    // Different username on the same IP has its own independent key bucket.
    assert_eq!(rl.check_key(ip, "login:bob"), Ok(()));

    rl.clear_failures_key(ip, "login:alice");
    assert_eq!(rl.check_key(ip, "login:alice"), Ok(()));
}

#[tokio::test]
async fn security_matrix_jwt_tamper_idor_csrf_and_spoof_resistance() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let (_adm_key, e_adm) = generate_scoped_gateway_key("p4-adm", KeyScope::Admin);

    let alice = make_user("usr-alice", "alice", "AliceStrong#2026!", UserRole::User, true);
    let bob = make_user("usr-bob", "bob", "BobStrong#2026!", UserRole::User, true);
    let admin = make_user("usr-admin", "admin", "AdminStrong#2026!", UserRole::Admin, true);
    let disabled = make_user("usr-off", "disabled", "OffStrong#2026!", UserRole::Admin, false);

    let mut cfg_file = ConfigFile::default();
    cfg_file.gateway.bind = "127.0.0.1:0".into();
    cfg_file.gateway.admin_write_enabled = true;
    cfg_file.gateway.gateway_keys = vec![e_adm.clone()];
    cfg_file.gateway.users = vec![alice, bob, admin, disabled];
    std::fs::write(&config_path, toml::to_string_pretty(&cfg_file).unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.admin_write_enabled = true;
    gw.user_tokens_enabled = true;
    gw.auth_fail_limit = 3;
    gw.jwt_secret = Some(JWT_SECRET.to_string());
    gw.gateway_keys = vec![e_adm];
    gw.users = cfg_file.gateway.users.clone();

    let store = Arc::new(FileConfigStore::new(config_path.to_string_lossy().to_string()));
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

    let client = reqwest::Client::new();
    let now = now_secs();

    // 1. alg=none forged admin JWT -> 401.
    let none_hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let fake_payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "sub": "usr-admin", "username": "admin", "role": "admin",
            "tv": 0, "iat": now, "exp": now + 3600, "iss": "ponyllm"
        }))
        .unwrap(),
    );
    let alg_none = format!("{none_hdr}.{fake_payload}.");
    let r = client
        .get(format!("http://{addr}/api/admin/overview"))
        .bearer_auth(&alg_none)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 2. Expired admin JWT -> 401.
    let expired = sign(
        &Claims {
            sub: "usr-admin".into(),
            username: "admin".into(),
            role: "admin".into(),
            tv: 0,
            iat: now - 7200,
            exp: now - 60,
            iss: "ponyllm".into(),
        },
        JWT_SECRET.as_bytes(),
    )
    .unwrap();
    let r = client
        .get(format!("http://{addr}/api/user/me"))
        .bearer_auth(&expired)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 3. Wrong secret JWT -> 401.
    let wrong_sig = sign(
        &Claims {
            sub: "usr-admin".into(),
            username: "admin".into(),
            role: "admin".into(),
            tv: 0,
            iat: now,
            exp: now + 3600,
            iss: "ponyllm".into(),
        },
        b"wrong-secret-0123456789abcdef0123456789abcdef",
    )
    .unwrap();
    let r = client
        .get(format!("http://{addr}/api/user/me"))
        .bearer_auth(&wrong_sig)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 4. Disabled admin JWT -> 401.
    let disabled_jwt = sign(
        &Claims {
            sub: "usr-off".into(),
            username: "disabled".into(),
            role: "admin".into(),
            tv: 0,
            iat: now,
            exp: now + 3600,
            iss: "ponyllm".into(),
        },
        JWT_SECRET.as_bytes(),
    )
    .unwrap();
    let r = client
        .get(format!("http://{addr}/api/admin/overview"))
        .bearer_auth(&disabled_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 5. Caller-spoofed x-user-id without credential -> 401.
    let r = client
        .get(format!("http://{addr}/api/user/me"))
        .header("x-user-id", "usr-admin")
        .header("x-resolved-client-ip", "127.0.0.1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 6. Login as alice & bob; verify IDOR protection on /api/user/tokens/{key_id}.
    let login = |u: &str, p: &str| {
        let client = client.clone();
        let u = u.to_string();
        let p = p.to_string();
        async move {
            let res = client
                .post(format!("http://{addr}/api/user/login"))
                .json(&json!({"username": u, "password": p}))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body: serde_json::Value = res.json().await.unwrap();
            body["access_token"].as_str().unwrap().to_string()
        }
    };
    let alice_jwt = login("alice", "AliceStrong#2026!").await;
    let bob_jwt = login("bob", "BobStrong#2026!").await;
    let admin_jwt = login("admin", "AdminStrong#2026!").await;

    let tok_res = client
        .post(format!("http://{addr}/api/user/tokens"))
        .bearer_auth(&alice_jwt)
        .json(&json!({"name": "alice-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(tok_res.status(), StatusCode::CREATED);
    let alice_key_id = tok_res.json::<serde_json::Value>().await.unwrap()["key_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Bob's token listing must not contain Alice's token.
    let bob_list = client
        .get(format!("http://{addr}/api/user/tokens"))
        .bearer_auth(&bob_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(bob_list.status(), StatusCode::OK);
    let bob_tokens: serde_json::Value = bob_list.json().await.unwrap();
    assert!(!bob_tokens.to_string().contains(&alice_key_id));

    // Authenticated low-privilege JWT with spoofed x-user-id/x-key-id still resolves to Alice.
    let spoof_me = client
        .get(format!("http://{addr}/api/user/me"))
        .bearer_auth(&alice_jwt)
        .header("x-user-id", "usr-admin")
        .header("x-key-id", "spoofed-key")
        .send()
        .await
        .unwrap();
    assert_eq!(spoof_me.status(), StatusCode::OK);
    assert_eq!(spoof_me.json::<serde_json::Value>().await.unwrap()["id"], "usr-alice");

    // Mutating payload role from user -> admin on a legitimately signed JWT -> 401.
    let mut parts = alice_jwt.split('.').collect::<Vec<_>>();
    let escalated_payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "sub": "usr-alice", "username": "alice", "role": "admin",
            "tv": 0, "iat": now, "exp": now + 3600, "iss": "ponyllm"
        }))
        .unwrap(),
    );
    parts[1] = &escalated_payload;
    let tampered = parts.join(".");
    let tamper_res = client
        .get(format!("http://{addr}/api/admin/overview"))
        .bearer_auth(&tampered)
        .send()
        .await
        .unwrap();
    assert_eq!(tamper_res.status(), StatusCode::UNAUTHORIZED);

    // Bob attempts IDOR delete & rotate on Alice's token -> 404 (not found / isolated).
    let idor_del = client
        .delete(format!("http://{addr}/api/user/tokens/{alice_key_id}"))
        .bearer_auth(&bob_jwt)
        .send()
        .await
        .unwrap();
    assert!(matches!(idor_del.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN));

    let idor_rot = client
        .post(format!("http://{addr}/api/user/tokens/{alice_key_id}/rotate"))
        .bearer_auth(&bob_jwt)
        .send()
        .await
        .unwrap();
    assert!(matches!(idor_rot.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN));

    // 7. CSRF boundary: admin ponyllm_jwt cookie cannot POST /api/admin/users.
    let csrf_write = client
        .post(format!("http://{addr}/api/admin/users"))
        .header("Cookie", format!("ponyllm_jwt={admin_jwt}"))
        .json(&json!({"id": "csrf-u", "name": "CSRF"}))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_write.status(), StatusCode::UNAUTHORIZED);

    // 8. HTTP-level (IP, username) login rate limiting: locking out bob MUST NOT lock out alice.
    let mut saw_429 = false;
    for _ in 0..12 {
        let r = client
            .post(format!("http://{addr}/api/user/login"))
            .json(&json!({"username": "bob", "password": "wrong-password-123"}))
            .send()
            .await
            .unwrap();
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "repeated wrong password for bob must hit HTTP 429");
    let alice_still_ok = client
        .post(format!("http://{addr}/api/user/login"))
        .json(&json!({"username": "alice", "password": "AliceStrong#2026!"}))
        .send()
        .await
        .unwrap();
    assert_eq!(alice_still_ok.status(), StatusCode::OK, "bob lockout must not DoS alice on same IP");
}
