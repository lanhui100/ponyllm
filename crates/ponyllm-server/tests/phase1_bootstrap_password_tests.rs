//! Phase 1 regression tests: idempotent initial admin bootstrap, strong password
//! policy, server-side `must_change_password` 403 gate, and atomic JWT re-issuance.

use std::net::SocketAddr;
use std::sync::Arc;

use ponyllm_config::{generate_scoped_gateway_key, ConfigFile, KeyScope, UserEntry, UserRole};
use ponyllm_core::password::{
    generate_bootstrap_password, generate_salt, hash_password, validate_password_strength,
    PBKDF2_ITERATIONS,
};
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::routes::user::bootstrap_initial_admin_if_needed;
use ponyllm_server::{create_app, AppState, GatewayConfig};
use reqwest::StatusCode;
use serde_json::json;

const JWT_SECRET: &str = "phase1-test-jwt-secret-0123456789abcdef0123456789abcdef";

#[test]
fn password_policy_and_bootstrap_generator() {
    assert!(validate_password_strength("short1!A").is_err());
    assert!(validate_password_strength("alllowercasechars").is_err());
    assert!(validate_password_strength("StrongPass123!").is_ok());

    let generated = generate_bootstrap_password();
    assert!(generated.chars().count() >= 16);
    assert!(validate_password_strength(&generated).is_ok());
}

#[tokio::test]
async fn bootstrap_creates_admin_once_and_enforces_must_change_password_gate() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let (_adm_key, e_adm) = generate_scoped_gateway_key("boot-adm", KeyScope::Admin);

    let mut cfg_file = ConfigFile::default();
    cfg_file.gateway.bind = "127.0.0.1:0".into();
    cfg_file.gateway.admin_write_enabled = true;
    cfg_file.gateway.gateway_keys = vec![e_adm.clone()];
    std::fs::write(&config_path, toml::to_string_pretty(&cfg_file).unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.admin_write_enabled = true;
    gw.user_tokens_enabled = true;
    gw.jwt_secret = Some(JWT_SECRET.to_string());
    gw.gateway_keys = vec![e_adm];

    let store = Arc::new(FileConfigStore::new(config_path.to_string_lossy().to_string()));
    let state = Arc::new(AppState::new(gw).with_config_store(store));

    // 1. First bootstrap creates exactly one admin with must_change_password = true.
    let created = bootstrap_initial_admin_if_needed(&state).await;
    assert!(created.is_some(), "first bootstrap must create initial admin");
    let (username, init_pw) = created.unwrap();
    assert!(validate_password_strength(&init_pw).is_ok());

    // 2. Second bootstrap is a strict no-op (never resets existing admin).
    let second = bootstrap_initial_admin_if_needed(&state).await;
    assert!(second.is_none(), "second bootstrap must be a no-op");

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

    // 3. Login with initial password returns must_change_password: true.
    let login_res = client
        .post(format!("http://{addr}/api/user/login"))
        .json(&json!({"username": username, "password": init_pw}))
        .send()
        .await
        .unwrap();
    assert_eq!(login_res.status(), StatusCode::OK);
    let login_body: serde_json::Value = login_res.json().await.unwrap();
    let old_jwt = login_body["access_token"].as_str().unwrap().to_string();
    assert_eq!(login_body["user"]["must_change_password"], true);

    // 4. Protected endpoints are blocked with 403 password_change_required.
    let admin_res = client
        .get(format!("http://{addr}/api/admin/overview"))
        .bearer_auth(&old_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(admin_res.status(), StatusCode::FORBIDDEN);
    let err_body: serde_json::Value = admin_res.json().await.unwrap();
    assert_eq!(err_body["error"]["code"], "password_change_required");

    let tok_res = client
        .get(format!("http://{addr}/api/user/tokens"))
        .bearer_auth(&old_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(tok_res.status(), StatusCode::FORBIDDEN);

    // 5. /api/user/me remains reachable.
    let me_res = client
        .get(format!("http://{addr}/api/user/me"))
        .bearer_auth(&old_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(me_res.status(), StatusCode::OK);

    // 6. Weak password rejected with 400.
    let weak_res = client
        .put(format!("http://{addr}/api/user/me/password"))
        .bearer_auth(&old_jwt)
        .json(&json!({"old_password": init_pw, "new_password": "123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(weak_res.status(), StatusCode::BAD_REQUEST);

    // 7. Valid strong password clears flag, invalidates old JWT, returns fresh JWT.
    let new_pw = "NewStrong!Pass2026";
    let change_res = client
        .put(format!("http://{addr}/api/user/me/password"))
        .bearer_auth(&old_jwt)
        .json(&json!({"old_password": init_pw, "new_password": new_pw}))
        .send()
        .await
        .unwrap();
    assert_eq!(change_res.status(), StatusCode::OK);
    let change_body: serde_json::Value = change_res.json().await.unwrap();
    assert_eq!(change_body["must_change_password"], false);
    let fresh_jwt = change_body["access_token"].as_str().unwrap().to_string();

    // Old JWT is immediately invalidated (401).
    let old_after = client
        .get(format!("http://{addr}/api/user/me"))
        .bearer_auth(&old_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(old_after.status(), StatusCode::UNAUTHORIZED);

    // Fresh JWT immediately unlocks /api/admin/overview (200).
    let fresh_after = client
        .get(format!("http://{addr}/api/admin/overview"))
        .bearer_auth(&fresh_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(fresh_after.status(), StatusCode::OK);

    // 8. Admin reset-password sets must_change_password = true again.
    let regular_salt = generate_salt();
    let bob = UserEntry {
        id: "usr-bob".into(),
        name: "Bob".into(),
        enabled: true,
        allowed_models: None,
        max_tokens: None,
        created_at: 1000,
        username: Some("bob".into()),
        password_hash: Some(hash_password("BobInitial!123", &regular_salt, PBKDF2_ITERATIONS)),
        role: UserRole::User,
        token_version: 0,
        must_change_password: false,
    };
    ponyllm_server::user_admin::mirror_user_upsert(&state, bob.clone());
    // Persist bob into config file so reset-password finds him.
    {
        let raw = std::fs::read_to_string(&config_path).unwrap();
        let mut f: ConfigFile = toml::from_str(&raw).unwrap();
        f.gateway.users.push(bob);
        std::fs::write(&config_path, toml::to_string_pretty(&f).unwrap()).unwrap();
    }
    let reset_res = client
        .post(format!("http://{addr}/api/user/admin/users/usr-bob/reset-password"))
        .bearer_auth(&fresh_jwt)
        .json(&json!({"new_password": "ResetTemp!Pass99"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset_res.status(), StatusCode::OK);
    assert!(
        state.user_tracker.get_user("usr-bob").unwrap().must_change_password,
        "reset-password must force password change on next login"
    );
}
