//! Plugin manifest, capability declarations, and hotspot-tiered config schema.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Current host plugin API version (major.minor).
pub const PLUGIN_API_VERSION: &str = "1.0";

/// Origin / execution model of a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// Compiled into `ponyllm-plugins` and registered in-process.
    Builtin,
    /// Out-of-process sidecar communicating over loopback HTTP or Unix socket.
    ExternalSidecar,
}

/// Capabilities a plugin can provide independently (control plane vs data plane).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    /// Resolves/refreshes authentication headers (API key, OAuth, Cookie, etc.).
    Auth,
    /// Probes upstream quota windows (5h/daily/weekly remaining + reset times).
    QuotaProbe,
    /// Resolves static or dynamic outbound proxy routes / exit IPs.
    EgressProxy,
    /// Invokes upstream inference directly (data-plane proxy for non-standard protocols/CLI).
    DataPlaneInvoke,
    /// Discovers live model catalog for the provider.
    ModelCatalog,
    /// Maps provider-specific HTTP errors to standardized pool error types.
    ErrorClassifier,
}

/// UI hotspot tier used by the console's progressive-disclosure form engine
/// so plugin settings never bloat the top-level screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigTier {
    /// L1: Required or daily high-frequency settings shown in the primary wizard/card.
    Hot,
    /// L2: Common tuning settings shown inside the slide-out detail drawer.
    #[default]
    Warm,
    /// L3: Expert/low-frequency settings collapsed by default in the drawer.
    Cold,
}

/// Primitive field type for schema-driven UI rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigFieldType {
    String,
    Integer,
    Number,
    Boolean,
    StringList,
}

/// Declarative description of one plugin configuration field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginConfigField {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub field_type: ConfigFieldType,
    #[serde(default)]
    pub tier: ConfigTier,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_values: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

/// Self-describing metadata for a provider/proxy plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginManifest {
    /// Stable lowercase slug identifier (e.g. `"antigravity"`, `"zen-free-egress"`).
    pub id: String,
    /// Human-readable display name shown in the console.
    pub display_name: String,
    /// Semantic version of the plugin implementation.
    pub version: String,
    /// Host API version targeted by the plugin (e.g. `"1.0"`).
    pub api_version: String,
    pub kind: PluginKind,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    /// Default upstream wire protocol (e.g. `"chat"`, `"anthropic"`, `"antigravity"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_protocol: Option<String>,
    /// Whether this plugin takes over data-plane inference calls (`false` = control-plane only).
    #[serde(default)]
    pub supports_data_plane: bool,
    /// Ordered configuration fields with hotspot tier annotations (`hot` / `warm` / `cold`).
    #[serde(default)]
    pub config_fields: Vec<PluginConfigField>,
}

impl PluginManifest {
    /// Check whether this manifest declares a specific capability.
    pub fn has_capability(&self, cap: PluginCapability) -> bool {
        self.capabilities.contains(&cap)
    }

    /// Emit a standard JSON Schema object annotated with `x-order` and `x-tier`
    /// so frontends can render hotspot-tiered dynamic forms without custom code.
    pub fn to_json_schema(&self) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        let mut order = Vec::new();

        for field in &self.config_fields {
            order.push(serde_json::Value::String(field.key.clone()));
            if field.required {
                required.push(serde_json::Value::String(field.key.clone()));
            }
            let mut prop = serde_json::Map::new();
            match field.field_type {
                ConfigFieldType::String => {
                    prop.insert("type".into(), "string".into());
                }
                ConfigFieldType::Integer => {
                    prop.insert("type".into(), "integer".into());
                }
                ConfigFieldType::Number => {
                    prop.insert("type".into(), "number".into());
                }
                ConfigFieldType::Boolean => {
                    prop.insert("type".into(), "boolean".into());
                }
                ConfigFieldType::StringList => {
                    prop.insert("type".into(), "array".into());
                    prop.insert("items".into(), serde_json::json!({ "type": "string" }));
                }
            }
            prop.insert("title".into(), field.title.clone().into());
            if !field.description.is_empty() {
                prop.insert("description".into(), field.description.clone().into());
            }
            let tier_str = match field.tier {
                ConfigTier::Hot => "hot",
                ConfigTier::Warm => "warm",
                ConfigTier::Cold => "cold",
            };
            prop.insert("x-tier".into(), tier_str.into());
            if field.secret {
                prop.insert("x-secret".into(), true.into());
            }
            if let Some(default) = &field.default {
                prop.insert("default".into(), default.clone());
            }
            if !field.enum_values.is_empty() {
                prop.insert(
                    "enum".into(),
                    serde_json::Value::Array(
                        field
                            .enum_values
                            .iter()
                            .cloned()
                            .map(serde_json::Value::String)
                            .collect(),
                    ),
                );
            }
            if let Some(min) = field.min {
                prop.insert("minimum".into(), serde_json::json!(min));
            }
            if let Some(max) = field.max {
                prop.insert("maximum".into(), serde_json::json!(max));
            }
            properties.insert(field.key.clone(), serde_json::Value::Object(prop));
        }

        let mut root = serde_json::Map::new();
        root.insert("type".into(), "object".into());
        root.insert("properties".into(), serde_json::Value::Object(properties));
        root.insert("x-order".into(), serde_json::Value::Array(order));
        if !required.is_empty() {
            root.insert("required".into(), serde_json::Value::Array(required));
        }
        serde_json::Value::Object(root)
    }
}

/// Validate a plugin slug ID (`[a-z0-9][a-z0-9_-]{0,63}`).
pub fn is_valid_plugin_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Check major-version compatibility between a plugin's `api_version` and host `PLUGIN_API_VERSION`.
pub fn is_api_version_compatible(plugin_api: &str) -> bool {
    let parse_part = |p: &str| -> Option<u32> {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse::<u32>().ok()
    };
    let parse_major_minor = |v: &str| -> Option<(u32, u32)> {
        let mut parts = v.split('.');
        let major = parse_part(parts.next()?)?;
        let minor = match parts.next() {
            Some(m) => parse_part(m)?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some((major, minor))
    };
    let Some((host_maj, host_min)) = parse_major_minor(PLUGIN_API_VERSION) else {
        return false;
    };
    let Some((plug_maj, plug_min)) = parse_major_minor(plugin_api) else {
        return false;
    };
    plug_maj == host_maj && plug_min <= host_min
}
