//! ponyllm-core: Core runtime, key pooling, failover and telemetry.

pub mod budget;
pub mod discovery;
pub mod endpoints;
pub mod error;
pub mod executor;
pub mod jwt;
pub mod password;
pub mod pool;
pub mod sentry;
pub mod telemetry;
pub mod token_quota;
pub mod user;

pub use budget::{
    gateway_key_entity, micro_usd_to_usd, now_unix_secs, upstream_key_entity,
    upstream_provider_entity, usd_to_micro_usd_ceil, BudgetPeriod, BudgetRefusal,
    BudgetReservation, BudgetRule, BudgetTracker, SpendCapConfig,
};
pub use discovery::{resolve_config_path, resolve_config_path_from};
pub use endpoints::{
    canonicalize_model_name, model_aliases, normalize_chat_completions_url, normalize_gemini_url,
    normalize_messages_url, normalize_responses_url, normalize_systemone_url,
    same_model_modulo_free_suffix, strip_free_suffix,
};
pub use error::{CoreError, GatewayErrorKind, Result};
pub use executor::*;
pub use jwt::{Claims, JwtError};
pub use pool::*;
pub use telemetry::*;
pub use token_quota::{TokenQuotaError, TokenQuotaTracker};
pub use user::{
    role_has_permission, role_permissions, Permission, UserCheckError, UserEntry, UserQuotaTracker,
    UserRole,
};
