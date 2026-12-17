//! TOML serialization & deserialization round-trip tests for P1-1 retry policy
//! fields on `GatewaySection` and `ProviderSection`, verifying no `ValueAfterTable`
//! error occurs when tables (`keys`, `model_configs`, `rate_limits`, `aggregate_models`)
//! are populated.

use ponyllm_config::ConfigFile;

#[test]
fn toml_round_trip_with_retry_policy_and_populated_tables() {
    let raw = r#"
[gateway]
bind = "127.0.0.1:8080"
max_retries = 4
retry_codes = [408, 422]
pass_codes = [402]

[[gateway.aggregate_models]]
name = "agg-fast"
models = ["demo/m1"]

[providers.demo]
base_url = "https://demo.example/v1"
default_model = "m1"
models = ["m1"]
retry_codes = [400, 404]
pass_codes = [429]
max_retries = 2

[providers.demo.rate_limits]
rpm = 60

[[providers.demo.model_configs]]
name = "m1"

[[providers.demo.keys]]
id = "k1"
api_key = "sk-test"
"#;

    let parsed: ConfigFile = toml::from_str(raw).expect("TOML should parse cleanly");
    assert_eq!(parsed.gateway.retry_codes, vec![408, 422]);
    assert_eq!(parsed.gateway.pass_codes, vec![402]);
    let demo = parsed.providers.get("demo").expect("demo provider present");
    assert_eq!(demo.retry_policy.retry_codes, vec![400, 404]);
    assert_eq!(demo.retry_policy.pass_codes, vec![429]);
    assert_eq!(demo.retry_policy.max_retries, Some(2));

    // Must serialize back to TOML without `ValueAfterTable`!
    let serialized = toml::to_string_pretty(&parsed)
        .expect("ConfigFile with populated tables and retry_policy must serialize cleanly");
    let reparsed: ConfigFile =
        toml::from_str(&serialized).expect("re-serialized TOML must parse cleanly");
    assert_eq!(reparsed.gateway.retry_codes, vec![408, 422]);
    assert_eq!(reparsed.gateway.pass_codes, vec![402]);
    let demo2 = reparsed.providers.get("demo").unwrap();
    assert_eq!(demo2.retry_policy, demo.retry_policy);
}
