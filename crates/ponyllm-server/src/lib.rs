//! ponyllm-server: Axum HTTP and SSE gateway service for ponyllm.

pub mod admin_audit;
pub mod admin_store;
pub mod alerts;
pub mod app;
pub mod auth;
pub mod auth_ratelimit;
pub mod cluster_telemetry;
pub mod config;
pub mod config_poller;
pub mod egress;
pub mod extractors;
pub mod frames;
pub mod model_lifecycle;
pub mod model_liveness;
pub mod pg_conn;
pub mod refresh_lock;
pub mod routes;
pub mod segments;
pub mod serve;
pub mod session;
pub mod state;
mod state_snapshot;
pub mod loop_guard;
pub mod patience;
pub mod plugin_host;
pub mod streaming;
pub mod telemetry_snapshot;
pub mod user_admin;

pub use app::create_app;
pub use config::{EffectiveProxy, GatewayConfig, ModelSpec, ProviderConfig};
pub use extractors::{
    format_exhausted_message, project_anthropic_error, project_openai_error, AppJson,
};
pub use state::AppState;
