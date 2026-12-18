//! Thread-safe runtime plugin registry supporting built-in and external sidecar plugins.

use crate::error::{PluginError, PluginResult};
use crate::manifest::{
    is_api_version_compatible, is_valid_plugin_id, PluginKind, PluginManifest, PLUGIN_API_VERSION,
};
use crate::traits::ProviderPlugin;
use crate::types::redact_url_for_display;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use utoipa::ToSchema;

struct RegistryEntry {
    plugin: Arc<dyn ProviderPlugin>,
    enabled: bool,
    endpoint: Option<String>,
}

/// Read-only summary of a registered plugin (safe to expose over Admin API).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginRegistrationSummary {
    pub manifest: PluginManifest,
    pub enabled: bool,
    /// Optional redacted transport descriptor for external sidecars (e.g. `http://127.0.0.1:9101`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Hotspot-tiered JSON Schema generated from `manifest.config_fields`.
    pub config_schema: serde_json::Value,
}

/// Thread-safe registry of built-in and external sidecar plugins.
#[derive(Default)]
pub struct PluginRegistry {
    entries: RwLock<HashMap<String, RegistryEntry>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn validate_manifest(manifest: &PluginManifest) -> PluginResult<()> {
        if !is_valid_plugin_id(&manifest.id) {
            return Err(PluginError::InvalidManifest(format!(
                "invalid plugin id '{}': expected lowercase alphanumeric slug (1..=64 chars)",
                manifest.id
            )));
        }
        if manifest.display_name.trim().is_empty() {
            return Err(PluginError::InvalidManifest(format!(
                "plugin '{}' display_name must not be empty",
                manifest.id
            )));
        }
        if !is_api_version_compatible(&manifest.api_version) {
            return Err(PluginError::IncompatibleApiVersion {
                actual: manifest.api_version.clone(),
                expected: format!("^{}", PLUGIN_API_VERSION),
            });
        }
        Ok(())
    }

    /// Register a new plugin (fails on duplicate ID).
    pub fn register(&self, plugin: Arc<dyn ProviderPlugin>) -> PluginResult<()> {
        let manifest = plugin.manifest();
        Self::validate_manifest(manifest)?;
        let id = manifest.id.clone();

        let mut map = self.entries.write();
        if map.contains_key(&id) {
            return Err(PluginError::AlreadyRegistered(id));
        }
        map.insert(
            id,
            RegistryEntry {
                plugin,
                enabled: true,
                endpoint: None,
            },
        );
        Ok(())
    }

    /// Register or replace an external sidecar plugin (refuses to overwrite a built-in plugin).
    pub fn upsert_external(
        &self,
        plugin: Arc<dyn ProviderPlugin>,
        endpoint: String,
    ) -> PluginResult<()> {
        let manifest = plugin.manifest();
        Self::validate_manifest(manifest)?;
        if manifest.kind != PluginKind::ExternalSidecar {
            return Err(PluginError::InvalidManifest(format!(
                "plugin '{}' must declare kind=external_sidecar",
                manifest.id
            )));
        }
        let id = manifest.id.clone();

        let mut map = self.entries.write();
        let preserved_enabled = if let Some(existing) = map.get(&id) {
            if existing.plugin.manifest().kind == PluginKind::Builtin {
                return Err(PluginError::SecurityRejected(format!(
                    "cannot overwrite built-in plugin '{}' with an external sidecar",
                    id
                )));
            }
            existing.enabled
        } else {
            true
        };
        map.insert(
            id,
            RegistryEntry {
                plugin,
                enabled: preserved_enabled,
                endpoint: Some(redact_url_for_display(&endpoint)),
            },
        );
        Ok(())
    }

    /// Remove an external plugin by ID. Built-in plugins cannot be unregistered (disable them instead).
    pub fn unregister_external(&self, id: &str) -> PluginResult<()> {
        let mut map = self.entries.write();
        let Some(existing) = map.get(id) else {
            return Err(PluginError::NotFound(id.to_string()));
        };
        if existing.plugin.manifest().kind == PluginKind::Builtin {
            return Err(PluginError::SecurityRejected(format!(
                "built-in plugin '{}' cannot be removed; disable it instead",
                id
            )));
        }
        map.remove(id);
        Ok(())
    }

    /// Enable or disable a registered plugin without losing its registration.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> PluginResult<()> {
        let mut map = self.entries.write();
        let Some(entry) = map.get_mut(id) else {
            return Err(PluginError::NotFound(id.to_string()));
        };
        entry.enabled = enabled;
        Ok(())
    }

    /// Look up an active (enabled) plugin by ID. Returns `None` if missing or disabled.
    pub fn get_active(&self, id: &str) -> Option<Arc<dyn ProviderPlugin>> {
        let map = self.entries.read();
        map.get(id)
            .filter(|e| e.enabled)
            .map(|e| Arc::clone(&e.plugin))
    }

    /// Look up a plugin by ID regardless of enabled state.
    pub fn get_any(&self, id: &str) -> Option<(Arc<dyn ProviderPlugin>, bool)> {
        let map = self.entries.read();
        map.get(id).map(|e| (Arc::clone(&e.plugin), e.enabled))
    }

    /// Find the first enabled plugin advertising `protocol` as its `default_protocol`.
    pub fn find_by_protocol(&self, protocol: &str) -> Option<Arc<dyn ProviderPlugin>> {
        let needle = protocol.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return None;
        }
        let map = self.entries.read();
        let mut matches: Vec<(&String, &RegistryEntry)> = map
            .iter()
            .filter(|(_, e)| {
                e.enabled
                    && e.plugin
                        .manifest()
                        .default_protocol
                        .as_deref()
                        .map(|p| p.eq_ignore_ascii_case(&needle))
                        .unwrap_or(false)
            })
            .collect();
        // Built-in plugins always take precedence over external sidecars so an external
        // sidecar cannot hijack a built-in protocol via a lexicographically smaller ID.
        matches.sort_by(|a, b| {
            let rank = |e: &RegistryEntry| match e.plugin.manifest().kind {
                PluginKind::Builtin => 0u8,
                PluginKind::ExternalSidecar => 1u8,
            };
            rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.cmp(b.0))
        });
        matches.into_iter().next().map(|(_, e)| Arc::clone(&e.plugin))
    }

    /// List all registered plugins sorted deterministically by ID.
    pub fn list_summaries(&self) -> Vec<PluginRegistrationSummary> {
        let map = self.entries.read();
        let mut items: Vec<PluginRegistrationSummary> = map
            .values()
            .map(|e| {
                let manifest = e.plugin.manifest().clone();
                let config_schema = manifest.to_json_schema();
                PluginRegistrationSummary {
                    manifest,
                    enabled: e.enabled,
                    endpoint: e.endpoint.clone(),
                    config_schema,
                }
            })
            .collect();
        items.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
        items
    }

    pub fn len(&self) -> usize {
        self.entries.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.read().is_empty()
    }
}

impl std::fmt::Debug for PluginRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let map = self.entries.read();
        let mut ids: Vec<&str> = map.keys().map(String::as_str).collect();
        ids.sort_unstable();
        f.debug_struct("PluginRegistry")
            .field("count", &ids.len())
            .field("plugins", &ids)
            .finish()
    }
}
