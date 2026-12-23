//! Integration tests for Item 1 (P0):
//! - Concurrency-aware budget reservation (Reserve/Release) preventing burst overshoot
//! - RAII release on upstream failure (no leaked headroom)
//! - Model-subset local exclusion (exhausted model subset skipped in `auto` routing)
//! - Upstream provider-level spend cap automatic failover
//! - Upstream key-level spend cap automatic key exclusion

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use ponyllm_config::{generate_scoped_gateway_key, KeyScope};
use ponyllm_core::pool::{ApiKeyEntry, BillingMode, KeyPool, ModelTier, RoutingStrategy};
use ponyllm_core::{BudgetPeriod, BudgetRule, SpendCapConfig};
use ponyllm_server::{create_app, AppState, GatewayConfig, ModelSpec, ProviderConfig};
use serde_json::{json, Value};

#[derive(Clone)]
struct MockUpstreamState {
    provider_tag: String,
    delay_ms: u64,
    fail_first_n_500: usize,
    prompt_tokens: u64,
    completion_tokens: u64,
    hits: Arc<AtomicUsize>,
    seen_auths: Arc<parking_lot::Mutex<Vec<String>>>,
}

async fn spawn_mock_upstream(state: MockUpstreamState) -> (SocketAddr, MockUpstreamState) {
    let st = state.clone();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |AxumState(s): AxumState<MockUpstreamState>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let hit_no = s.hits.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Some(auth) = headers.get("authorization").and_then(|h| h.to_str().ok()) {
                        s.seen_auths.lock().push(auth.to_string());
                    }
                    if s.delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(s.delay_ms)).await;
                    }
                    if hit_no <= s.fail_first_n_500 {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "error": {
                                    "message": "simulated upstream 500",
                                    "type": "server_error"
                                }
                            })),
                        );
                    }
                    let model = body
                        .get("model")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": format!("chatcmpl-{}", s.provider_tag),
                            "object": "chat.completion",
                            "created": 1700000000,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": format!("from:{} model:{}", s.provider_tag, model)
                                },
                                "finish_reason": "stop"
                            }],
                            "usage": {
                                "prompt_tokens": s.prompt_tokens,
                                "completion_tokens": s.completion_tokens,
                                "total_tokens": s.prompt_tokens + s.completion_tokens
                            }
                        })),
                    )
                },
            ),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, st)
}

async fn spawn_gateway(gw_config: GatewayConfig, pools: HashMap<String, KeyPool>) -> SocketAddr {
    let state = Arc::new(AppState::new(gw_config));
    for (name, pool) in pools {
        state.register_pool(&name, Arc::new(pool));
    }
    let app = create_app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

fn make_pool(provider: &str, keys: Vec<ApiKeyEntry>) -> KeyPool {
    let pool = KeyPool::new(provider, RoutingStrategy::Priority);
    for k in keys {
        pool.add_key(k);
    }
    pool
}

fn make_provider_cfg(
    base_url: String,
    model: &str,
    tier: ModelTier,
    input_price: f64,
    output_price: f64,
    spend_caps: Vec<SpendCapConfig>,
    key_spend_caps: HashMap<String, Vec<SpendCapConfig>>,
    configured_key_ids: Vec<String>,
) -> ProviderConfig {
    let spec = ModelSpec {
        name: model.to_string(),
        tier,
        context_window: "128K".to_string(),
        max_output: "16K".to_string(),
        input_types: vec!["text".to_string()],
        output_types: vec!["text".to_string()],
        billing_mode: Some(BillingMode::Metered),
        input_price: Some(input_price),
        cached_price: Some(0.0),
        output_price: Some(output_price),
        pricing_mode: None,
        pricing_periods: Vec::new(),
        display_name: None,
        temperature: None,
        top_p: None,
        protocol: None,
        base_url: None,
        thinking_default: None,
        thinking_max: None,
        thinking_efforts: std::collections::BTreeMap::new(),
        proxy: None,
        timeout_secs: None,
        priority: None,
        rate_limits: None,
        fallbacks: Vec::new(),
        expires_at: None,
        lifecycle_note: None,
    };
    ProviderConfig {
        base_url,
        default_model: model.to_string(),
        strategy: "priority".to_string(),
        billing_mode: BillingMode::Metered,
        input_price,
        cached_price: 0.0,
        output_price,
        models: vec![model.to_string()],
        model_specs: vec![spec],
        spend_caps,
        key_spend_caps,
        configured_key_ids,
        ..ProviderConfig::default()
    }
}

#[tokio::test]
async fn test_concurrent_burst_reservation_blocks_overshoot_and_sets_retry_after() {
    let (up_addr, up_state) = spawn_mock_upstream(MockUpstreamState {
        provider_tag: "slow-up".into(),
        delay_ms: 120,
        fail_first_n_500: 0,
        prompt_tokens: 10,
        completion_tokens: 10,
        hits: Arc::new(AtomicUsize::new(0)),
        seen_auths: Arc::new(parking_lot::Mutex::new(Vec::new())),
    })
    .await;

    let (plaintext, mut key_entry) = generate_scoped_gateway_key("burst-key", KeyScope::Inference);
    // Each request reserves est_tokens = 16 + 64 = 80 tokens (prompt "hi" -> 16, default output 64).
    // Limit = 160 tokens -> at most 2 concurrent requests may pass simultaneously!
    key_entry.budget_rules.push(BudgetRule {
        period: BudgetPeriod::Hourly,
        max_tokens: Some(160),
        max_micro_usd: None,
        models: None,
    });

    let mut gw = GatewayConfig::default();
    gw.gateway_keys.push(key_entry);
    gw.providers.insert(
        "p1".into(),
        make_provider_cfg(
            format!("http://{up_addr}/v1"),
            "gpt-4o-mini",
            ModelTier::Standard,
            1.0,
            2.0,
            Vec::new(),
            HashMap::new(),
            vec!["k1".into()],
        ),
    );
    let mut pools = HashMap::new();
    pools.insert(
        "p1".into(),
        make_pool("p1", vec![ApiKeyEntry::new("k1", "sk-up-1", 1, 10), ApiKeyEntry::new("k2", "sk-up-2", 2, 10)]),
    );
    let gw_addr = spawn_gateway(gw, pools).await;

    let client = reqwest::Client::new();
    let mut handles = Vec::new();
    for _ in 0..5 {
        let c = client.clone();
        let tok = plaintext.clone();
        handles.push(tokio::spawn(async move {
            c.post(format!("http://{gw_addr}/v1/chat/completions"))
                .header("Authorization", format!("Bearer {tok}"))
                .json(&json!({
                    "model": "gpt-4o-mini",
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .send()
                .await
                .unwrap()
        }));
    }

    let mut ok_count = 0usize;
    let mut too_many_count = 0usize;
    let mut saw_retry_after = false;
    for h in handles {
        let resp = h.await.unwrap();
        match resp.status() {
            StatusCode::OK => ok_count += 1,
            StatusCode::TOO_MANY_REQUESTS => {
                too_many_count += 1;
                if resp.headers().get("retry-after").is_some() {
                    saw_retry_after = true;
                }
                let body: Value = resp.json().await.unwrap();
                assert_eq!(body["error"]["code"], "budget_exhausted");
            }
            other => panic!("unexpected status {other}"),
        }
    }

    assert_eq!(ok_count, 2, "at most 2 concurrent requests fit in 160-token budget");
    assert_eq!(too_many_count, 3, "remaining 3 burst requests must be rejected with 429");
    assert!(saw_retry_after, "429 response must include Retry-After header");
    assert_eq!(up_state.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_raii_reservation_released_on_upstream_error() {
    let (up_addr, _) = spawn_mock_upstream(MockUpstreamState {
        provider_tag: "flaky-up".into(),
        delay_ms: 10,
        fail_first_n_500: 1,
        prompt_tokens: 0,
        completion_tokens: 0,
        hits: Arc::new(AtomicUsize::new(0)),
        seen_auths: Arc::new(parking_lot::Mutex::new(Vec::new())),
    })
    .await;

    let (plaintext, mut key_entry) = generate_scoped_gateway_key("raii-key", KeyScope::Inference);
    // Tight budget: only 1 request worth of estimated tokens (80).
    key_entry.budget_rules.push(BudgetRule {
        period: BudgetPeriod::Hourly,
        max_tokens: Some(80),
        max_micro_usd: None,
        models: None,
    });

    let mut gw = GatewayConfig::default();
    gw.gateway_keys.push(key_entry);
    gw.providers.insert(
        "p1".into(),
        make_provider_cfg(
            format!("http://{up_addr}/v1"),
            "gpt-4o-mini",
            ModelTier::Standard,
            1.0,
            2.0,
            Vec::new(),
            HashMap::new(),
            vec!["k1".into()],
        ),
    );
    let mut pools = HashMap::new();
    pools.insert(
        "p1".into(),
        make_pool("p1", vec![ApiKeyEntry::new("k1", "sk-up-1", 1, 10), ApiKeyEntry::new("k2", "sk-up-2", 2, 10)]),
    );
    let gw_addr = spawn_gateway(gw, pools).await;

    let client = reqwest::Client::new();
    // Request 1 fails upstream with 500 -> reservation MUST be released via RAII Drop.
    let r1 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(r1.status(), StatusCode::TOO_MANY_REQUESTS);

    // Request 2 must NOT get 429 (if reservation leaked, 80+80 > 80 would return 429).
    let r2 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(
        r2.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "failed request must release reservation instead of leaking budget"
    );
}

#[tokio::test]
async fn test_model_subset_local_exclusion_routes_auto_to_remaining_model() {
    let (claude_addr, _) = spawn_mock_upstream(MockUpstreamState {
        provider_tag: "claude-provider".into(),
        delay_ms: 0,
        fail_first_n_500: 0,
        prompt_tokens: 100,
        completion_tokens: 100,
        hits: Arc::new(AtomicUsize::new(0)),
        seen_auths: Arc::new(parking_lot::Mutex::new(Vec::new())),
    })
    .await;
    let (gpt_addr, _) = spawn_mock_upstream(MockUpstreamState {
        provider_tag: "gpt-provider".into(),
        delay_ms: 0,
        fail_first_n_500: 0,
        prompt_tokens: 20,
        completion_tokens: 20,
        hits: Arc::new(AtomicUsize::new(0)),
        seen_auths: Arc::new(parking_lot::Mutex::new(Vec::new())),
    })
    .await;

    let (plaintext, mut key_entry) = generate_scoped_gateway_key("subset-key", KeyScope::Inference);
    // Exhaust `claude-*` after 100 tokens, leaving `gpt-*` unrestricted.
    key_entry.budget_rules.push(BudgetRule {
        period: BudgetPeriod::Daily,
        max_tokens: Some(100),
        max_micro_usd: None,
        models: Some(vec!["claude-*".to_string()]),
    });

    let mut gw = GatewayConfig::default();
    gw.gateway_keys.push(key_entry);
    gw.providers.insert(
        "p_claude".into(),
        make_provider_cfg(
            format!("http://{claude_addr}/v1"),
            "claude-sonnet-4",
            ModelTier::Flagship,
            3.0,
            15.0,
            Vec::new(),
            HashMap::new(),
            vec!["kc".into()],
        ),
    );
    gw.providers.insert(
        "p_gpt".into(),
        make_provider_cfg(
            format!("http://{gpt_addr}/v1"),
            "gpt-4o-mini",
            ModelTier::Standard,
            0.15,
            0.60,
            Vec::new(),
            HashMap::new(),
            vec!["kg".into()],
        ),
    );

    let mut pools = HashMap::new();
    pools.insert(
        "p_claude".into(),
        make_pool("p_claude", vec![ApiKeyEntry::new("kc", "sk-c", 1, 10)]),
    );
    pools.insert(
        "p_gpt".into(),
        make_pool("p_gpt", vec![ApiKeyEntry::new("kg", "sk-g", 1, 10)]),
    );
    let gw_addr = spawn_gateway(gw, pools).await;
    let client = reqwest::Client::new();

    // 1. First request directly hits claude-sonnet-4 and settles 200 tokens (> 100 cap).
    let r1 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({
            "model": "claude-sonnet-4",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    // 2. Direct call to claude-sonnet-4 is now rejected with 429.
    let r2 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({
            "model": "claude-sonnet-4",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS);

    // 3. `model = "auto"` locally excludes `claude-*` and routes cleanly to `gpt-provider`!
    let r3 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let body3: Value = r3.json().await.unwrap();
    let content = body3["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(
        content.contains("from:gpt-provider"),
        "expected auto to route to gpt-provider after claude-* exhausted, got: {content}"
    );
}

#[tokio::test]
async fn test_upstream_provider_and_key_spend_cap_failover() {
    let (p1_addr, p1_state) = spawn_mock_upstream(MockUpstreamState {
        provider_tag: "provider-a".into(),
        delay_ms: 0,
        fail_first_n_500: 0,
        // At $1000/1M tokens, 1000 tokens = $1.00 > $0.50 cap
        prompt_tokens: 500,
        completion_tokens: 500,
        hits: Arc::new(AtomicUsize::new(0)),
        seen_auths: Arc::new(parking_lot::Mutex::new(Vec::new())),
    })
    .await;
    let (p2_addr, p2_state) = spawn_mock_upstream(MockUpstreamState {
        provider_tag: "provider-b".into(),
        delay_ms: 0,
        fail_first_n_500: 0,
        prompt_tokens: 500,
        completion_tokens: 500,
        hits: Arc::new(AtomicUsize::new(0)),
        seen_auths: Arc::new(parking_lot::Mutex::new(Vec::new())),
    })
    .await;

    let (plaintext, key_entry) = generate_scoped_gateway_key("cap-key", KeyScope::Inference);
    let mut gw = GatewayConfig::default();
    gw.gateway_keys.push(key_entry);

    // provider-a has 2 keys: k1 capped at $0.50, k2 uncapped, and provider-level cap $1.50.
    // Request 1 uses k1 -> costs $1.00 -> k1 is capped ($1.00 >= $0.50).
    // Request 2 excludes k1 and uses k2 -> costs $1.00 -> provider-a total $2.00 >= $1.50 cap!
    // Request 3 skips provider-a completely and fails over to provider-b!
    let mut k_caps = HashMap::new();
    k_caps.insert(
        "k1".to_string(),
        vec![SpendCapConfig {
            period: BudgetPeriod::Daily,
            max_micro_usd: 500_000, // $0.50
        }],
    );
    let mut p1_cfg = make_provider_cfg(
        format!("http://{p1_addr}/v1"),
        "shared-model",
        ModelTier::Standard,
        1000.0,
        1000.0,
        vec![SpendCapConfig {
            period: BudgetPeriod::Daily,
            max_micro_usd: 1_500_000, // $1.50
        }],
        k_caps,
        vec!["k1".into(), "k2".into()],
    );
    p1_cfg.model_specs[0].priority = Some(100);

    let mut p2_cfg = make_provider_cfg(
        format!("http://{p2_addr}/v1"),
        "shared-model",
        ModelTier::Standard,
        1000.0,
        1000.0,
        Vec::new(),
        HashMap::new(),
        vec!["kb".into()],
    );
    p2_cfg.model_specs[0].priority = Some(10);

    gw.providers.insert("provider_a".into(), p1_cfg);
    gw.providers.insert("provider_b".into(), p2_cfg);

    let mut pools = HashMap::new();
    pools.insert(
        "provider_a".into(),
        make_pool(
            "provider_a",
            vec![
                ApiKeyEntry::new("k1", "sk-key-1", 1, 10),
                ApiKeyEntry::new("k2", "sk-key-2", 2, 10),
            ],
        ),
    );
    pools.insert(
        "provider_b".into(),
        make_pool("provider_b", vec![ApiKeyEntry::new("kb", "sk-key-b", 1, 10)]),
    );
    let gw_addr = spawn_gateway(gw, pools).await;
    let client = reqwest::Client::new();

    // Req 1 -> provider_a / sk-key-1
    let r1 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({"model": "shared-model", "messages": [{"role": "user", "content": "1"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value = r1.json().await.unwrap();
    assert!(b1["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .contains("from:provider-a"));

    // Req 2 -> provider_a / sk-key-2 (k1 spend-capped!)
    let r2 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({"model": "shared-model", "messages": [{"role": "user", "content": "2"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2: Value = r2.json().await.unwrap();
    assert!(b2["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .contains("from:provider-a"));

    // Req 3 -> provider_b / sk-key-b (provider_a spend-capped!)
    let r3 = client
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .header("Authorization", format!("Bearer {plaintext}"))
        .json(&json!({"model": "shared-model", "messages": [{"role": "user", "content": "3"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let b3: Value = r3.json().await.unwrap();
    assert!(b3["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .contains("from:provider-b"));

    let p1_auths = p1_state.seen_auths.lock().clone();
    assert_eq!(
        p1_auths,
        vec!["Bearer sk-key-1".to_string(), "Bearer sk-key-2".to_string()],
        "k1 must be excluded after hitting its spend cap"
    );
    assert_eq!(p2_state.hits.load(Ordering::SeqCst), 1);
}
