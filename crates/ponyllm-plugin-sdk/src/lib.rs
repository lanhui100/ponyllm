//! `ponyllm-plugin-sdk`: orthogonal plugin traits, hotspot-tiered manifest
//! schema, and runtime registry for `ponyllm`.

pub mod error;
pub mod manifest;
pub mod registry;
pub mod traits;
pub mod types;

pub use error::{PluginError, PluginErrorClassification, PluginResult};
pub use manifest::{
    is_api_version_compatible, is_valid_plugin_id, ConfigFieldType, ConfigTier, PluginCapability,
    PluginConfigField, PluginKind, PluginManifest, PLUGIN_API_VERSION,
};
pub use registry::{PluginRegistrationSummary, PluginRegistry};
pub use traits::{AuthProvider, ProviderPlugin, QuotaProbe, UpstreamTransport};
pub use types::{
    redact_url_for_display, AuthCredential, AuthResolveRequest, EgressResolveRequest, EgressRoute,
    InvokeBody, InvokeRequest, InvokeResponse, PluginByteStream, PluginHealth, PluginHealthStatus,
    PluginModelEntry, QuotaSnapshot, QuotaWindowSnapshot,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct DummyPlugin {
        manifest: PluginManifest,
    }

    impl ProviderPlugin for DummyPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }
    }

    fn sample_manifest(id: &str, kind: PluginKind, api_version: &str) -> PluginManifest {
        PluginManifest {
            id: id.to_string(),
            display_name: format!("Plugin {id}"),
            version: "0.1.0".to_string(),
            api_version: api_version.to_string(),
            kind,
            description: "sample".to_string(),
            capabilities: vec![PluginCapability::Auth],
            default_protocol: Some("custom-proto".to_string()),
            supports_data_plane: false,
            config_fields: vec![
                PluginConfigField {
                    key: "api_key".into(),
                    title: "API Key".into(),
                    description: "Provider key".into(),
                    field_type: ConfigFieldType::String,
                    tier: ConfigTier::Hot,
                    required: true,
                    secret: true,
                    default: None,
                    enum_values: vec![],
                    min: None,
                    max: None,
                },
                PluginConfigField {
                    key: "timeout_secs".into(),
                    title: "Timeout".into(),
                    description: "Request timeout".into(),
                    field_type: ConfigFieldType::Integer,
                    tier: ConfigTier::Cold,
                    required: false,
                    secret: false,
                    default: Some(serde_json::json!(30)),
                    enum_values: vec![],
                    min: Some(1.0),
                    max: Some(300.0),
                },
            ],
        }
    }

    #[test]
    fn manifest_emits_tiered_json_schema() {
        let m = sample_manifest("demo", PluginKind::Builtin, PLUGIN_API_VERSION);
        let schema = m.to_json_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["x-order"], serde_json::json!(["api_key", "timeout_secs"]));
        assert_eq!(schema["required"], serde_json::json!(["api_key"]));
        assert_eq!(schema["properties"]["api_key"]["x-tier"], "hot");
        assert_eq!(schema["properties"]["api_key"]["x-secret"], true);
        assert_eq!(schema["properties"]["timeout_secs"]["x-tier"], "cold");
        assert_eq!(schema["properties"]["timeout_secs"]["minimum"], 1.0);
    }

    #[test]
    fn debug_redacts_secrets_and_proxy_credentials() {
        let req = AuthResolveRequest {
            provider_id: "p".into(),
            account_id: "a".into(),
            force_refresh: false,
            secret_material: Some("sk-super-secret-value".into()),
            config: serde_json::json!({"token": "hidden-config-val"}),
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("sk-super-secret-value"));
        assert!(!dbg.contains("hidden-config-val"));

        let cred = AuthCredential {
            headers: vec![("Authorization".into(), "Bearer secret-jwt".into())],
            expires_at: None,
            account_hint: Some("alice@example.com".into()),
        };
        assert!(!format!("{cred:?}").contains("secret-jwt"));

        let route = EgressRoute {
            proxy_url: Some("http://user:pass123@proxy.example.com:8080/path?token=xyz".into()),
            upstream_url_override: None,
            extra_headers: vec![("Proxy-Authorization".into(), "Basic abc".into())],
            session_sticky_key: None,
            ttl_secs: None,
        };
        let rdbg = format!("{route:?}");
        assert!(!rdbg.contains("pass123"));
        assert!(!rdbg.contains("token=xyz"));
        assert!(!rdbg.contains("Basic abc"));
        assert!(rdbg.contains("http://proxy.example.com:8080/path"));
    }

    #[test]
    fn registry_enforces_security_and_builtin_protocol_precedence() {
        let reg = PluginRegistry::new();

        // Strict API version parsing rejects whitespace and '+' signs
        assert!(!is_api_version_compatible(" 1.0 "));
        assert!(!is_api_version_compatible("+1.0"));
        assert!(!is_api_version_compatible("2.0"));
        assert!(is_api_version_compatible("1.0"));

        // Invalid slug rejected
        let bad_id = Arc::new(DummyPlugin {
            manifest: sample_manifest("Bad Space", PluginKind::Builtin, PLUGIN_API_VERSION),
        });
        assert!(matches!(reg.register(bad_id), Err(PluginError::InvalidManifest(_))));

        // Register built-in
        let builtin = Arc::new(DummyPlugin {
            manifest: sample_manifest("z-builtin", PluginKind::Builtin, "1.0"),
        });
        reg.register(builtin).expect("register built-in");

        // External sidecar with lexicographically smaller ID cannot hijack built-in protocol
        let ext = Arc::new(DummyPlugin {
            manifest: sample_manifest("0-ext", PluginKind::ExternalSidecar, "1.0"),
        });
        reg.upsert_external(ext, "http://user:pass@127.0.0.1:9100/?secret=1".into())
            .expect("upsert external");
        assert_eq!(
            reg.find_by_protocol("custom-proto")
                .expect("resolved")
                .manifest()
                .id,
            "z-builtin"
        );
        assert!(reg.find_by_protocol("   ").is_none());

        // Endpoint summary is redacted
        let summaries = reg.list_summaries();
        let ext_sum = summaries.iter().find(|s| s.manifest.id == "0-ext").unwrap();
        assert_eq!(ext_sum.endpoint.as_deref(), Some("http://127.0.0.1:9100/"));

        // Disabling an external plugin is preserved across upsert_external
        reg.set_enabled("0-ext", false).expect("disable ext");
        let ext2 = Arc::new(DummyPlugin {
            manifest: sample_manifest("0-ext", PluginKind::ExternalSidecar, "1.0"),
        });
        reg.upsert_external(ext2, "http://127.0.0.1:9101".into())
            .expect("re-upsert external");
        assert!(reg.get_active("0-ext").is_none());

        // Built-in cannot be overwritten or removed
        let hijack = Arc::new(DummyPlugin {
            manifest: sample_manifest("z-builtin", PluginKind::ExternalSidecar, "1.0"),
        });
        assert!(matches!(
            reg.upsert_external(hijack, "http://127.0.0.1:9999".into()),
            Err(PluginError::SecurityRejected(_))
        ));
        assert!(matches!(
            reg.unregister_external("z-builtin"),
            Err(PluginError::SecurityRejected(_))
        ));
    }
}
