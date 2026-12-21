use ponyllm_core::pool::*;
use ponyllm_server::routes::models::ParsedRequestModel;
use ponyllm_server::{AppState, GatewayConfig, ModelSpec, ProviderConfig};
use std::collections::HashMap;

#[test]
fn test_node_latency_metrics_dynamic_update_and_speed_scoring() {
    let mut providers = HashMap::new();

    let p_fast = ProviderConfig {
        egress_pool: vec![],
        egress_strategy: "round_robin".to_string(),

        rate_limits: None,
        base_url: "https://fast.example.com".to_string(),
        default_model: "test-model".to_string(),
        strategy: "round_robin".to_string(),
        billing_mode: BillingMode::Metered,
        input_price: 1.0,
        cached_price: 0.5,
        output_price: 2.0,
        models: vec!["test-model".to_string()],
        model_specs: vec![ModelSpec {
            rate_limits: None,
            priority: None,
            name: "test-model".to_string(),
            tier: ModelTier::Standard,
            context_window: "128K".to_string(),
            max_output: "8K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
            ..Default::default()
        }],
        default_protocol: None,
        chat_url: None,
        responses_url: None,
        messages_url: None,
        proxy: None,
        timeout_secs: None,
        ttfb_timeout_secs: None,
        ..Default::default()
    };

    let p_slow = ProviderConfig {
        egress_pool: vec![],
        egress_strategy: "round_robin".to_string(),

        rate_limits: None,
        base_url: "https://slow.example.com".to_string(),
        default_model: "test-model".to_string(),
        strategy: "round_robin".to_string(),
        billing_mode: BillingMode::Metered,
        input_price: 1.0,
        cached_price: 0.5,
        output_price: 2.0,
        models: vec!["test-model".to_string()],
        model_specs: vec![ModelSpec {
            rate_limits: None,
            priority: None,
            name: "test-model".to_string(),
            tier: ModelTier::Standard,
            context_window: "128K".to_string(),
            max_output: "8K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
            ..Default::default()
        }],
        default_protocol: None,
        chat_url: None,
        responses_url: None,
        messages_url: None,
        proxy: None,
        timeout_secs: None,
        ttfb_timeout_secs: None,
        ..Default::default()
    };

    providers.insert("fast_node".to_string(), p_fast);
    providers.insert("slow_node".to_string(), p_slow);

    let gw_config = GatewayConfig {
        providers,
        ..Default::default()
    };

    let state = AppState::new(gw_config);

    // Initial state: both are cold defaults (TTFT=800ms, TPS=40)
    let fast_m = state.get_or_create_node_metrics("fast_node");
    let slow_m = state.get_or_create_node_metrics("slow_node");
    assert_eq!(fast_m.get_ttft_ms(), 800.0);
    assert_eq!(slow_m.get_ttft_ms(), 800.0);

    // Now simulate dynamic metric feedback from actual requests:
    // fast_node: TTFT 120ms, TPS 120
    fast_m.update(Some(120.0), Some(120.0), false);
    fast_m.update(Some(110.0), Some(130.0), false);

    // slow_node: TTFT 1800ms, TPS 15
    slow_m.update(Some(1800.0), Some(15.0), false);
    slow_m.update(Some(1900.0), Some(12.0), false);

    // Metrics must have drifted from cold defaults via EWMA
    assert!(fast_m.get_ttft_ms() < 600.0);
    assert!(fast_m.get_tps() > 50.0);
    assert!(slow_m.get_ttft_ms() > 1000.0);
    assert!(slow_m.get_tps() < 35.0);

    // Resolve with Speed strategy: fast_node MUST be ranked first!
    let parsed = ParsedRequestModel::parse("test-model");
    let targets = state
        .resolve_routed_targets(&parsed, Some(GatewayRoutingStrategy::Speed))
        .unwrap();

    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].provider_name, "fast_node");
    assert_eq!(targets[1].provider_name, "slow_node");
}

#[test]
fn test_speed_strategy_tie_band_and_cold_node_probing_via_app_state() {
    use std::sync::Arc;

    let mut cfg = GatewayConfig::default();
    let mut p1 = ProviderConfig::default();
    p1.base_url = "https://p1.example/v1".into();
    p1.default_model = "demo-model".into();
    p1.models = vec!["demo-model".into()];
    let mut p2 = ProviderConfig::default();
    p2.base_url = "https://p2.example/v1".into();
    p2.default_model = "demo-model".into();
    p2.models = vec!["demo-model".into()];
    cfg.providers = HashMap::from([("p1".to_string(), p1), ("p2".to_string(), p2)]);

    let state = AppState::new(cfg);
    let pool1 = Arc::new(KeyPool::new("p1", RoutingStrategy::RoundRobin));
    pool1.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 1));
    let pool2 = Arc::new(KeyPool::new("p2", RoutingStrategy::RoundRobin));
    pool2.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 1));
    state.register_pool("p1", pool1);
    state.register_pool("p2", pool2);

    // Measure p1 as fast; leave p2 unmeasured (cold).
    state.get_or_create_node_metrics("p1").update(Some(100.0), Some(100.0), false);

    let parsed = ParsedRequestModel::parse("demo-model");
    // First 4 non-pinned requests pick measured p1; 5th probes unmeasured p2.
    for i in 1..=5 {
        let targets = state
            .resolve_routed_targets(&parsed, Some(GatewayRoutingStrategy::Speed))
            .unwrap();
        if i < 5 {
            assert_eq!(targets[0].provider_name, "p1", "req {i} should pick measured p1");
        } else {
            assert_eq!(targets[0].provider_name, "p2", "req 5 should probe cold p2");
        }
    }
}

#[test]
fn test_smart_and_pace_quota_routing_via_app_state() {
    use std::sync::Arc;

    let mut cfg = GatewayConfig::default();
    let mut p_heavy = ProviderConfig::default();
    p_heavy.base_url = "https://heavy.example/v1".into();
    p_heavy.default_model = "quota-model".into();
    p_heavy.models = vec!["quota-model".into()];
    let mut p_light = ProviderConfig::default();
    p_light.base_url = "https://light.example/v1".into();
    p_light.default_model = "quota-model".into();
    p_light.models = vec!["quota-model".into()];
    cfg.providers = HashMap::from([
        ("heavy".to_string(), p_heavy),
        ("light".to_string(), p_light),
    ]);

    let state = AppState::new(cfg);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    let pool_heavy = Arc::new(KeyPool::new("heavy", RoutingStrategy::RoundRobin));
    let k_heavy = ApiKeyEntry::new("kh", "sk-h", 1, 1);
    k_heavy.usage_tracker.observe_upstream_probe(now_ms, 0.25);
    pool_heavy.add_key(k_heavy);

    let pool_light = Arc::new(KeyPool::new("light", RoutingStrategy::RoundRobin));
    let k_light = ApiKeyEntry::new("kl", "sk-l", 1, 1);
    k_light.usage_tracker.observe_upstream_probe(now_ms, 0.85);
    pool_light.add_key(k_light);

    state.register_pool("heavy", pool_heavy);
    state.register_pool("light", pool_light);

    let parsed = ParsedRequestModel::parse("quota-model");
    let smart_targets = state
        .resolve_routed_targets(&parsed, Some(GatewayRoutingStrategy::Smart))
        .unwrap();
    assert_eq!(smart_targets[0].provider_name, "light");

    let pace_targets = state
        .resolve_routed_targets(&parsed, Some(GatewayRoutingStrategy::Pace))
        .unwrap();
    assert_eq!(pace_targets[0].provider_name, "light");
}
