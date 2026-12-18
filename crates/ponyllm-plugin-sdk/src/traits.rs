//! Four orthogonal dyn-safe traits forming the `ponyllm` plugin contract.

use crate::error::{PluginError, PluginErrorClassification, PluginResult};
use crate::manifest::PluginManifest;
use crate::types::{
    AuthCredential, AuthResolveRequest, EgressResolveRequest, EgressRoute, InvokeRequest,
    InvokeResponse, PluginHealth, PluginModelEntry, QuotaSnapshot,
};
use async_trait::async_trait;

/// Orthogonal Trait 1: Authentication & credential refresh lifecycle.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn resolve_credential(&self, req: &AuthResolveRequest) -> PluginResult<AuthCredential>;
}

/// Orthogonal Trait 2: Upstream quota-window probing (5h / daily / weekly).
#[async_trait]
pub trait QuotaProbe: Send + Sync {
    async fn probe_quota(
        &self,
        account_id: &str,
        credential: &AuthCredential,
        config: &serde_json::Value,
    ) -> PluginResult<QuotaSnapshot>;
}

/// Orthogonal Trait 3: Egress/proxy routing, error classification, and optional data-plane invoke.
#[async_trait]
pub trait UpstreamTransport: Send + Sync {
    /// Resolve outbound proxy / exit route for this request (default: direct dial).
    async fn resolve_egress(&self, _req: &EgressResolveRequest) -> PluginResult<EgressRoute> {
        Ok(EgressRoute::default())
    }

    /// Map provider-specific HTTP status/body/headers into a standardized
    /// [`PluginErrorClassification`]. Returning `None` falls back to host defaults.
    fn classify_error(
        &self,
        _status: u16,
        _body: &str,
        _headers: &[(String, String)],
    ) -> Option<PluginErrorClassification> {
        None
    }

    /// Optional data-plane request execution for non-standard protocols or CLI bridges.
    /// Control-plane-only plugins inherit this default and never sit on the inference hot path.
    async fn invoke(&self, _req: InvokeRequest) -> PluginResult<InvokeResponse> {
        Err(PluginError::Unsupported(
            "plugin does not implement data-plane invoke".to_string(),
        ))
    }
}

/// Orthogonal Trait 4: Top-level plugin entrypoint exposing manifest & optional sub-traits.
#[async_trait]
pub trait ProviderPlugin: Send + Sync {
    fn manifest(&self) -> &PluginManifest;

    fn auth(&self) -> Option<&dyn AuthProvider> {
        None
    }

    fn quota(&self) -> Option<&dyn QuotaProbe> {
        None
    }

    fn transport(&self) -> Option<&dyn UpstreamTransport> {
        None
    }

    async fn list_models(&self, _config: &serde_json::Value) -> PluginResult<Vec<PluginModelEntry>> {
        Ok(Vec::new())
    }

    async fn health(&self) -> PluginHealth {
        PluginHealth::healthy(Some(0))
    }
}
