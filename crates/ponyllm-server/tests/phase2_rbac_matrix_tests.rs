//! Phase 2 RBAC regression & adversarial tests:
//! - Unified Permission model across `super_admin` / `admin` / `operator` / `auditor` / `user`
//! - Anti-escalation guards (non-admin cannot create users or modify roles)
//! - Last-admin protection (cannot delete, disable, or demote last enabled privileged admin)
//! - Role downgrade / disable automatically bumps `token_version` and revokes old JWT
//! - G4 persistent audit trail records `/api/user/admin/*` writes with authenticated actor and no password leakage

use std::net::SocketAddr;
use std::sync::Arc;

use ponyllm_config::{generate_scoped_gateway_key, ConfigFile, KeyScope, UserEntry, UserRole};
use ponyllm_core::password::{generate_salt, hash_password, PBKDF2_ITERATIONS};
use ponyllm_core::{role_has_permission, Permission};
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::{create_app, AppState, GatewayConfig};
use reqwest::StatusCode;
use serde_json::json;

const JWT_SECRET: &str = "phase2-test-jwt-secret-0123456789abcdef0123456789abcdef";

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

#[test]
fn role_permission_matrix_unit() {
    assert!(role_has_permission(UserRole::SuperAdmin, Permission::RoleManage));
    assert!(role_has_permission(UserRole::Admin, Permission::RoleManage));
    assert!(!role_has_permission(UserRole::Operator, Permission::RoleManage));
    assert!(!role_has_permission(UserRole::Operator, Permission::UserAdminWrite));
    assert!(role_has_permission(UserRole::Operator, Permission::AdminWrite));
    assert!(role_has_permission(UserRole::Operator, Permission::UserAdminRead));
    assert!(!role_has_permission(UserRole::Auditor, Permission::AdminWrite));
    assert!(role_has_permission(UserRole::Auditor, Permission::AdminRead));
    assert!(role_has_permission(UserRole::Auditor, Permission::UserAdminRead));
    assert!(!role_has_permission(UserRole::User, Permission::AdminRead));
}

#[tokio::test]
async fn rbac_enforcement_last_admin_revocation_and_audit_trail() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("ponyllm.toml");
    let (_adm_key, e_adm) = generate_scoped_gateway_key("p2-adm", KeyScope::Admin);

    let super_admin = make_user("usr-super", "sadmin", "SuperAdmin#2026!", UserRole::SuperAdmin);
    let operator = make_user("usr-op", "operator1", "OperatorPass#2026!", UserRole::Operator);
    let auditor = make_user("usr-aud", "auditor1", "AuditorPass#2026!", UserRole::Auditor);
    let regular = make_user("usr-bob", "bob", "RegularBob#2026!", UserRole::User);

    let mut cfg_file = ConfigFile::default();
    cfg_file.gateway.bind = "127.0.0.1:0".into();
    cfg_file.gateway.admin_write_enabled = true;
    cfg_file.gateway.gateway_keys = vec![e_adm.clone()];
    cfg_file.gateway.users = vec![
        super_admin.clone(),
        operator.clone(),
        auditor.clone(),
        regular.clone(),
    ];
    std::fs::write(&config_path, toml::to_string_pretty(&cfg_file).unwrap()).unwrap();

    let mut gw = GatewayConfig::default();
    gw.admin_write_enabled = true;
    gw.user_tokens_enabled = true;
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
            assert_eq!(res.status(), StatusCode::OK, "login failed for {u}");
            let body: serde_json::Value = res.json().await.unwrap();
            (body["access_token"].as_str().unwrap().to_string(), body)
        }
    };

    let (super_jwt, super_body) = login("sadmin", "SuperAdmin#2026!").await;
    assert_eq!(super_body["user"]["role"], "super_admin");
    assert!(super_body["user"]["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p == "role_manage"));

    let (op_jwt, _) = login("operator1", "OperatorPass#2026!").await;
    let (aud_jwt, _) = login("auditor1", "AuditorPass#2026!").await;
    let (bob_jwt, _) = login("bob", "RegularBob#2026!").await;

    // 1. Admin overview read: super_admin, operator, auditor allowed; user forbidden.
    for (name, tok, expected) in [
        ("super", &super_jwt, StatusCode::OK),
        ("operator", &op_jwt, StatusCode::OK),
        ("auditor", &aud_jwt, StatusCode::OK),
        ("user", &bob_jwt, StatusCode::FORBIDDEN),
    ] {
        let r = client
            .get(format!("http://{addr}/api/admin/overview"))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), expected, "overview status for {name}");
    }

    // 2. `/api/user/admin/users` GET: super_admin, operator, auditor allowed; user forbidden.
    for (name, tok, expected) in [
        ("super", &super_jwt, StatusCode::OK),
        ("operator", &op_jwt, StatusCode::OK),
        ("auditor", &aud_jwt, StatusCode::OK),
        ("user", &bob_jwt, StatusCode::FORBIDDEN),
    ] {
        let r = client
            .get(format!("http://{addr}/api/user/admin/users"))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), expected, "list users status for {name}");
    }

    // 3. Anti-escalation: operator and auditor cannot create/update/delete users.
    for (name, tok) in [("operator", &op_jwt), ("auditor", &aud_jwt)] {
        let r = client
            .post(format!("http://{addr}/api/user/admin/users"))
            .bearer_auth(tok)
            .json(&json!({"username": "evil", "password": "EvilPassword#2026!", "role": "super_admin"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{name} create must be 403");

        let r2 = client
            .put(format!("http://{addr}/api/user/admin/users/usr-op"))
            .bearer_auth(tok)
            .json(&json!({"role": "super_admin"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::FORBIDDEN, "{name} escalate must be 403");
    }

    // 4. Last-admin protection: cannot delete, disable, or demote the sole super_admin.
    let del_last = client
        .delete(format!("http://{addr}/api/user/admin/users/usr-super"))
        .bearer_auth(&super_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(del_last.status(), StatusCode::CONFLICT);
    assert_eq!(del_last.json::<serde_json::Value>().await.unwrap()["error"]["code"], "last_admin_protected");

    let disable_last = client
        .put(format!("http://{addr}/api/user/admin/users/usr-super"))
        .bearer_auth(&super_jwt)
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(disable_last.status(), StatusCode::CONFLICT);

    let demote_last = client
        .put(format!("http://{addr}/api/user/admin/users/usr-super"))
        .bearer_auth(&super_jwt)
        .json(&json!({"role": "user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(demote_last.status(), StatusCode::CONFLICT);

    // 4b. Operator MUST be blocked from privileged /api/admin write paths (gateway-keys, users, auth/rotate).
    for (label, url) in [
        ("issue-gateway-key", format!("http://{addr}/api/admin/gateway-keys")),
        ("create-legacy-user", format!("http://{addr}/api/admin/users")),
        ("rotate-auth", format!("http://{addr}/api/admin/auth/rotate")),
    ] {
        let r = client
            .post(&url)
            .bearer_auth(&op_jwt)
            .json(&json!({"name": "evil", "scope": "admin", "id": "evil-u"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "operator must be blocked on {label}");
    }

    // 4c. Legacy /api/admin/users DELETE also enforces last_admin_protected.
    let del_last_legacy = client
        .delete(format!("http://{addr}/api/admin/users/usr-super"))
        .header("If-Match", "\"0\"")
        .bearer_auth(&super_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(del_last_legacy.status(), StatusCode::CONFLICT);

    // 5. Downgrading operator -> user bumps token_version and immediately revokes old op_jwt.
    let down_op = client
        .put(format!("http://{addr}/api/user/admin/users/usr-op"))
        .header("x-admin-actor", "spoofed-actor")
        .bearer_auth(&super_jwt)
        .json(&json!({"role": "user"}))
        .send()
        .await
        .unwrap();
    assert_eq!(down_op.status(), StatusCode::OK);
    let down_body: serde_json::Value = down_op.json().await.unwrap();
    assert_eq!(down_body["token_version"], 1);

    let old_op_after = client
        .get(format!("http://{addr}/api/user/me"))
        .bearer_auth(&op_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(old_op_after.status(), StatusCode::UNAUTHORIZED);

    // 6. Create & reset-password & delete a temp user, then verify G4 audit trail.
    let secret_pw = "TempSecret#2026!XYZ";
    let created = client
        .post(format!("http://{addr}/api/user/admin/users"))
        .header("x-admin-actor", "spoofed-actor")
        .header("x-forwarded-for", "198.51.100.250")
        .bearer_auth(&super_jwt)
        .json(&json!({"username": "tempuser", "password": secret_pw, "role": "auditor"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_id = created.json::<serde_json::Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let reset_pw = "ResetSecret#2026!ABC";
    let reset = client
        .post(format!("http://{addr}/api/user/admin/users/{created_id}/reset-password"))
        .bearer_auth(&super_jwt)
        .json(&json!({"new_password": reset_pw}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);

    let deleted = client
        .delete(format!("http://{addr}/api/user/admin/users/{created_id}"))
        .bearer_auth(&super_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);

    let day = chrono::Utc::now().format("%Y%m%d").to_string();
    let audit_path = temp_dir.path().join(format!("admin-audit-{day}.jsonl"));
    let audit_text = std::fs::read_to_string(&audit_path).expect("audit log must exist");
    assert!(audit_text.contains("\"user.update\""));
    assert!(audit_text.contains("\"user.create\""));
    assert!(audit_text.contains("\"user.reset_password\""));
    assert!(audit_text.contains("\"user.delete\""));
    assert!(audit_text.contains("\"actor\":\"usr-super\""));
    assert!(!audit_text.contains("spoofed-actor"));
    assert!(!audit_text.contains("198.51.100.250"));
    assert!(!audit_text.contains(secret_pw));
    assert!(!audit_text.contains(reset_pw));
    assert!(!audit_text.contains("pbkdf2"));
}
