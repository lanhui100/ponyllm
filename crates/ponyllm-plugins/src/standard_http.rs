//! Built-in Standard HTTP plugin for OpenAI / Anthropic / Gemini API-key providers.

use crate::antigravity::validate_header_secret;
use async_trait::async_trait;
use ponyllm_plugin_sdk::{
    AuthCredential, AuthProvider, AuthResolveRequest, ConfigFieldType, ConfigTier,
    PluginCapability, PluginConfigField, PluginKind, PluginManifest, PluginResult, ProviderPlugin,
    PLUGIN_API_VERSION,
};

pub const STANDARD_HTTP_PLUGIN_ID: &str = "standard-http";

pub struct StandardHttpPlugin {
    manifest: PluginManifest,
}

impl StandardHttpPlugin {
    pub fn new() -> Self {
        Self {
            manifest: PluginManifest {
                id: STANDARD_HTTP_PLUGIN_ID.to_string(),
                display_name: "Standard HTTP API Key".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                api_version: PLUGIN_API_VERSION.to_string(),
                kind: PluginKind::Builtin,
                description: "Direct native Rust HTTP client for OpenAI, Anthropic, and Gemini compatible providers.".to_string(),
                capabilities: vec![PluginCapability::Auth],
                default_protocol: Some("chat".to_string()),
                supports_data_plane: false,
                config_fields: vec![
                    PluginConfigField {
                        key: "base_url".into(),
                        title: "Base URL".into(),
                        description: "Upstream API endpoint".into(),
                        field_type: ConfigFieldType::String,
                        tier: ConfigTier::Hot,
                        required: true,
                        secret: false,
                        default: None,
                        enum_values: vec![],
                        min: None,
                        max: None,
                    },
                    PluginConfigField {
                        key: "auth_header".into(),
                        title: "Auth Header Style".into(),
                        description: "Header format for sending the API key".into(),
                        field_type: ConfigFieldType::String,
                        tier: ConfigTier::Cold,
                        required: false,
                        secret: false,
                        default: Some(serde_json::json!("bearer")),
                        enum_values: vec!["bearer".into(), "x-api-key".into(), "x-goog-api-key".into()],
                        min: None,
                        max: None,
                    },
                ],
            },
        }
    }
}

impl Default for StandardHttpPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AuthProvider for StandardHttpPlugin {
    async fn resolve_credential(&self, req: &AuthResolveRequest) -> PluginResult<AuthCredential> {
        let key = validate_header_secret(
            req.secret_material.as_deref(),
            &format!("provider '{}' account '{}'", req.provider_id, req.account_id),
        )?;
        let style = req
            .config
            .get("auth_header")
            .and_then(|v| v.as_str())
            .unwrap_or("bearer");
        let header = match style {
            "x-api-key" => ("x-api-key".to_string(), key.to_string()),
            "x-goog-api-key" => ("x-goog-api-key".to_string(), key.to_string()),
            _ => ("Authorization".to_string(), format!("Bearer {key}")),
        };
        Ok(AuthCredential {
            headers: vec![header],
            expires_at: None,
            account_hint: Some(req.account_id.clone()),
        })
    }
}

#[async_trait]
impl ProviderPlugin for StandardHttpPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn auth(&self) -> Option<&dyn AuthProvider> {
        Some(self)
    }
}
