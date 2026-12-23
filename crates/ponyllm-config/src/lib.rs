//! ponyllm-config: shared TOML configuration model.
//!
//! Single source of truth for `ConfigFile` and its sections. The CLI keeps a
//! direct `ponyllm_config` imports across CLI/TUI/wizard and server;
//! the server crate consumes it through the `ConfigStore` boundary (WEB-03).

pub mod commercial;
pub mod config;
pub mod defaults;
pub mod lifecycle;
pub use ponyllm_core::executor::{RetryCodeDecision, RetryPolicyConfig};

pub use commercial::*;
pub use config::*;
pub use defaults::*;
