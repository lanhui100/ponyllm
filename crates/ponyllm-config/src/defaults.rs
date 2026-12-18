//! Default value helpers for `ponyllm-config` serde fields.

pub fn default_admin_write_enabled() -> bool {
    false
}

/// G3 default: wildcard `If-Match: *` stays accepted unless explicitly disabled.
pub fn default_admin_allow_wildcard_if_match() -> bool {
    true
}

pub fn default_antigravity_auto_refresh() -> bool {
    true
}

pub fn default_antigravity_refresh_interval_secs() -> u64 {
    86400
}

pub fn default_request_body_limit() -> usize {
    128 * 1024 * 1024 // 128MB
}

pub fn default_bind() -> String {
    "127.0.0.1:8080".to_string()
}
pub fn default_retries() -> usize {
    3
}
pub fn default_capacity() -> usize {
    200
}

/// Default total upstream budget: 20 minutes (see [`GatewaySection::upstream_timeout_secs`]).
pub fn default_upstream_timeout_secs() -> u64 {
    1200
}

/// Range guard shared by gateway/provider/model timeout overrides.
/// Accepts `60..=1800` seconds so a 0/1 typo cannot pin connections for
/// seconds or kill long streams instantly.
pub fn validate_upstream_timeout_secs(v: u64, label: &str) -> Result<(), String> {
    if (60..=1800).contains(&v) {
        Ok(())
    } else {
        Err(format!(
            "{} 必须在 60~1800 秒之间（收到 {}），防止误配导致长流被秒杀或死连占资源",
            label, v
        ))
    }
}
pub fn default_web_enabled() -> bool {
    true
}
pub fn default_web_dist_dir() -> String {
    "web/dist".to_string()
}
