//! `ponyllm-plugins`: built-in provider, subscription, and egress plugins.

pub mod antigravity;
pub mod standard_http;
pub mod zen_free;

pub use antigravity::{AntigravityBuiltinPlugin, ANTIGRAVITY_PLUGIN_ID};
pub use standard_http::{StandardHttpPlugin, STANDARD_HTTP_PLUGIN_ID};
pub use zen_free::{ZenFreeEgressPlugin, ZEN_FREE_EGRESS_PLUGIN_ID};

use ponyllm_plugin_sdk::{PluginRegistry, PluginResult};
use std::sync::Arc;

/// Register all first-party built-in plugins into the supplied [`PluginRegistry`].
pub fn register_builtin_plugins(registry: &PluginRegistry) -> PluginResult<()> {
    registry.register(Arc::new(StandardHttpPlugin::new()))?;
    registry.register(Arc::new(AntigravityBuiltinPlugin::new()))?;
    registry.register(Arc::new(ZenFreeEgressPlugin::default()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use ponyllm_core::pool::antigravity::{QuotaSummaryBucket, QuotaSummaryGroup};
    use ponyllm_core::pool::quota_routing::{score_smart, summarize_plugin_quota};
    use ponyllm_plugin_sdk::{
        AuthResolveRequest, EgressResolveRequest, PluginCapability, PluginError,
        PluginErrorClassification, ProviderPlugin, QuotaSnapshot, QuotaWindowSnapshot,
    };

    #[tokio::test]
    async fn builtin_registry_registers_all_and_bridges_quota_to_smart_routing() {
        let reg = PluginRegistry::new();
        register_builtin_plugins(&reg).expect("register built-ins");
        assert_eq!(reg.len(), 3);

        let ag = reg
            .get_active(ANTIGRAVITY_PLUGIN_ID)
            .expect("antigravity active");
        assert!(ag.manifest().has_capability(PluginCapability::Auth));
        assert!(ag.manifest().has_capability(PluginCapability::QuotaProbe));
        assert!(ag
            .manifest()
            .has_capability(PluginCapability::ErrorClassifier));

        // Disabling standard-http must NOT fall back to zen-free-egress for "chat"
        reg.set_enabled(STANDARD_HTTP_PLUGIN_ID, false).unwrap();
        assert!(reg.find_by_protocol("chat").is_none());

        // Control-character injection rejected
        let bad = ag
            .auth()
            .expect("auth")
            .resolve_credential(&AuthResolveRequest {
                provider_id: "ag".into(),
                account_id: "acct-1".into(),
                force_refresh: false,
                secret_material: Some("tok\r\nX-Evil: 1".into()),
                config: serde_json::json!({}),
            })
            .await;
        assert!(matches!(bad, Err(PluginError::SecurityRejected(_))));

        // 403 eligibility takes precedence over VALIDATION_REQUIRED
        let cls = ag.transport().expect("transport").classify_error(
            403,
            r#"{"status":"VALIDATION_REQUIRED","message":"Your current account is not eligible for CloudCode"}"#,
            &[],
        );
        assert!(matches!(
            cls,
            Some(PluginErrorClassification::AccountEligibility { .. })
        ));

        // QuotaProbe errors on missing quota_groups instead of silently returning empty
        let cred = ag
            .auth()
            .unwrap()
            .resolve_credential(&AuthResolveRequest {
                provider_id: "ag".into(),
                account_id: "acct-1".into(),
                force_refresh: false,
                secret_material: Some("ya29.valid".into()),
                config: serde_json::json!({}),
            })
            .await
            .unwrap();
        assert!(matches!(
            ag.quota()
                .unwrap()
                .probe_quota("acct-1", &cred, &serde_json::json!({}))
                .await,
            Err(PluginError::Quota(_))
        ));

        // Multi-window + exhausted account isolation in summarize_plugin_quota
        let now = Utc::now();
        let snap_healthy = AntigravityBuiltinPlugin::snapshot_from_groups(
            "acct-healthy",
            &[QuotaSummaryGroup {
                display_name: "Claude".into(),
                description: None,
                buckets: vec![
                    QuotaSummaryBucket {
                        bucket_id: "5h-claude".into(),
                        window: "5h".into(),
                        remaining_fraction: 0.65,
                        reset_time: Some(now + chrono::Duration::minutes(30)),
                        reset_time_raw: None,
                        display_name: Some("5h Claude".into()),
                        description: None,
                    },
                    QuotaSummaryBucket {
                        bucket_id: "weekly-claude".into(),
                        window: "weekly".into(),
                        remaining_fraction: 0.90,
                        reset_time: Some(now + chrono::Duration::days(5)),
                        reset_time_raw: None,
                        display_name: Some("Weekly Claude".into()),
                        description: None,
                    },
                ],
            }],
            true,
            None,
            now,
        );
        // Exhausted account resetting sooner (5m) must NOT pollute min_reset_secs
        let snap_exhausted = QuotaSnapshot {
            account_id: "acct-exhausted".into(),
            windows: vec![QuotaWindowSnapshot {
                window_id: "5h".into(),
                label: "5h".into(),
                remaining_fraction: 0.0,
                resets_at: Some(now + chrono::Duration::minutes(5)),
                window_duration_secs: Some(18_000),
                exhausted: false, // zero remaining still treated as exhausted
                captured_at: now,
            }],
            eligible: true,
            ineligible_reason: None,
            probed_at: now,
        };
        let sig = summarize_plugin_quota(&[snap_healthy, snap_exhausted], now, 120.0);
        assert_eq!(sig.active_keys, 1);
        assert!((sig.best_remaining_fraction.unwrap() - 0.65).abs() < 1e-6);
        assert_eq!(sig.window_duration_secs, 5 * 3600);
        assert!(sig.min_reset_secs.unwrap() >= 1700 && sig.min_reset_secs.unwrap() <= 1800);
        assert!(score_smart(&sig) < 1.0);
    }

    #[tokio::test]
    async fn zen_free_egress_plugin_rotates_validates_and_classifies() {
        let plugin = ZenFreeEgressPlugin::default();
        let cfg = serde_json::json!({
            "strategy": "round_robin",
            "proxy_urls": [
                "http://proxy1.example.com:8080",
                "socks5://proxy2.example.com:1080"
            ]
        });
        let r1 = plugin
            .transport()
            .unwrap()
            .resolve_egress(&EgressResolveRequest {
                provider_id: "zen".into(),
                account_id: None,
                model: None,
                session_key: None,
                config: cfg.clone(),
            })
            .await
            .unwrap();
        let r2 = plugin
            .transport()
            .unwrap()
            .resolve_egress(&EgressResolveRequest {
                provider_id: "zen".into(),
                account_id: None,
                model: None,
                session_key: None,
                config: cfg,
            })
            .await
            .unwrap();
        assert_eq!(r1.proxy_url.as_deref(), Some("http://proxy1.example.com:8080"));
        assert_eq!(r2.proxy_url.as_deref(), Some("socks5://proxy2.example.com:1080"));

        // Reject invalid proxy scheme
        let bad = plugin
            .transport()
            .unwrap()
            .resolve_egress(&EgressResolveRequest {
                provider_id: "zen".into(),
                account_id: None,
                model: None,
                session_key: None,
                config: serde_json::json!({ "proxy_urls": ["file:///etc/passwd"] }),
            })
            .await;
        assert!(matches!(bad, Err(PluginError::SecurityRejected(_))));

        // Case-insensitive 429 & 403 classification honoring Retry-After
        let cls429 = plugin.transport().unwrap().classify_error(
            429,
            "free usage limit reached",
            &[("Retry-After".into(), "120".into())],
        );
        assert_eq!(
            cls429,
            Some(PluginErrorClassification::QuotaExhausted {
                retry_after_secs: Some(120)
            })
        );
        let cls403 = plugin
            .transport()
            .unwrap()
            .classify_error(403, "FreeTierError: upgrade", &[]);
        assert_eq!(
            cls403,
            Some(PluginErrorClassification::QuotaExhausted {
                retry_after_secs: Some(900)
            })
        );
    }
}
