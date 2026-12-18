//! Phase 0 security & concurrency hardening regression tests.

use std::net::SocketAddr;
use std::sync::Arc;

use ponyllm_config::{
    generate_scoped_gateway_key, ConfigFile, KeyScope, UserEntry, UserRole,
};
use ponyllm_core::jwt::{sign, Claims};
use ponyllm_core::password::{generate_salt, hash_password, PBKDF2_ITERATIONS};
use ponyllm_core::UserQuotaTracker;
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::{create_app, AppState, GatewayConfig};
use reqwest::StatusCode;
use serde_json::json;

const JWT_SECRET: &str = "phase0-test-jwt-secret-0123456789abcdef0123456789abcdef";
const JWT_ISSUER: &str = "ponyllm";

fn make_user(id: &str, username: &str, pass: &str, role: UserRole) -> UserEntry {
    let salt = generate_salt();
    UserEntry {
        id: id.into(),
        name: username.into(),
        enabled: true,
        allowed_models: None,
        max_tokens: None,
        created_at: 1000,
        username: Some(username.into()),
        password_hash: Some(hash_password(pass, &salt, PBKDF2_ITERATIONS)),
        role,
        token_version: 0,
        must_change_password: false,
    }
}

fn mint_jwt(u: &UserEntry, role_override: Option<&str>) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let role = role_override.unwrap_or(match u.role {
        UserRole::Admin => "admin",
        UserRole::User => "user",
    });
    sign(
        &Claims {
            sub: u.id.clone(),
            username: u.username.clone().unwrap_or_default(),
            role: role.to_string(),
            tv: u.token_version,
            iat: now,
            exp: now + 3600,
            iss: JWT_ISSUER.to_string(),
        },
        JWT_SECRET.as_bytes(),
    )
    .unwrap()
}

#[test]
fn sync_users_removes_stale_and_preserves_used_tokens() {
    let tracker = UserQuotaTracker::new();
    let alice = make_user("usr-alice", "alice", "pass12345678", UserRole::User);
    let bob = make_user("usr-bob", "bob", "pass12345678", UserRole::User);
    tracker.upsert_user(alice.clone());
    tracker.upsert_user(bob);
    tracker.record_tokens("usr-alice", 420);

    // Sync with alice updated and bob removed, plus charlie added.
    let mut alice_v2 = alice;
    alice_v2.token_version = 3;
    let charlie = make_user("usr-charlie", "charlie", "pass12345678", UserRole::Admin);
    tracker.sync_users(&[alice_v2, charlie]);

    assert!(tracker.get_user("usr-bob").is_none(), "stale user must be pruned");
    assert_eq!(tracker.get_used_tokens("usr-alice"), 420, "used_tokens must be preserved");
    assert_eq!(tracker.get_user("usr-alice").unwrap().token_version, 3);
    assert!(tracker.get_user("usr-charlie").is_some());
}

#[tokio::test]
async fn jwt_cookie_admin_bridge_read_only_csrf_and_demotion_matrix() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let (_adm_key, e_adm) = generate_scoped_gateway_key("boot-adm", KeyScope::Admin);

    let admin = make_user("usr-admin", "admin", "admin-pass-1234", UserRole::Admin);
    let alice = make_user("usr-alice", "alice", "alice-pass-1234", UserRole::User);

    let mut cfg_file = ConfigFile::default();
    cfg_file.gateway.bind = "127.0.0.1:0".into();
    cfg_file.gateway.admin_write_enabled = true;
    cfg_file.gateway.gateway_keys = vec![e_adm.clone()];
    cfg_file.gateway.users = vec![admin.clone(), alice.clone()];
    std::fs::write(&config_path, toml::to_string_pretty(&cfg_file).unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.admin_write_enabled = true;
    gw.user_tokens_enabled = true;
    gw.jwt_secret = Some(JWT_SECRET.to_string());
    gw.gateway_keys = vec![e_adm];
    gw.users = vec![admin.clone(), alice.clone()];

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
    let admin_jwt = mint_jwt(&admin, None);
    let alice_jwt = mint_jwt(&alice, None);

    // 1. Admin ponyllm_jwt cookie on GET /api/admin/overview -> 200
    let res = client
        .get(format!("http://{addr}/api/admin/overview"))
        .header("Cookie", format!("ponyllm_jwt={admin_jwt}"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 2. Admin ponyllm_jwt cookie on POST /api/admin/users (AdminWrite) -> MUST NOT succeed (CSRF protection)
    let res = client
        .post(format!("http://{addr}/api/admin/users"))
        .header("Cookie", format!("ponyllm_jwt={admin_jwt}"))
        .json(&json!({"id": "csrf-usr", "name": "csrf"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 3. Regular user ponyllm_jwt cookie on GET /api/admin/overview -> 403
    let res = client
        .get(format!("http://{addr}/api/admin/overview"))
        .header("Cookie", format!("ponyllm_jwt={alice_jwt}"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 4. Tampered ponyllm_jwt cookie -> explicit 401
    let res = client
        .get(format!("http://{addr}/api/admin/overview"))
        .header("Cookie", "ponyllm_jwt=eyJhbGciOiJIUzI1NiJ9.tampered.sig")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 5. Demoting admin in-memory via mirror_user_upsert immediately invalidates old admin JWT
    let mut demoted = admin.clone();
    demoted.role = UserRole::User;
    ponyllm_server::user_admin::mirror_user_upsert(&state, demoted);
    assert_eq!(
        state.config.read().users.iter().find(|u| u.id == "usr-admin").unwrap().role,
        UserRole::User
    );
    let res = client
        .get(format!("http://{addr}/api/admin/overview"))
        .header("Cookie", format!("ponyllm_jwt={admin_jwt}"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn deployment_yaml_has_no_plaintext_jwt_secret() {
    let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/ponyllm-deployment.yaml");
    let content = std::fs::read_to_string(&manifest_path).expect("read ponyllm-deployment.yaml");
    let lines: Vec<&str> = content.lines().collect();
    let mut found = 0;
    for (idx, line) in lines.iter().enumerate() {
        if line.contains("name: PONYLLM_JWT_SECRET") {
            found += 1;
            let next = lines.get(idx + 1).copied().unwrap_or("");
            assert!(
                next.contains("valueFrom:"),
                "PONYLLM_JWT_SECRET at line {} must use secretKeyRef, not plaintext value: {}",
                idx + 1,
                next
            );
        }
    }
    assert_eq!(found, 4, "expected 4 PONYLLM_JWT_SECRET entries in deployment yaml");
}
