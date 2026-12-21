//! Transport-layer resilience primitives (Item 2 / P0):
//!
//! 1. **Multi-Base-URL Failover (`BaseUrlHealthTracker`)**: per-provider backup
//!    `fallback_base_urls` with exponential unhealthy cooldown and automatic
//!    recovery, preserving request endpoint suffixes across URL switches.
//! 2. **HTTP/2 TLS Auto-Downgrade to HTTP/1.1 (`Http1FallbackRegistry`)**:
//!    per-host TTL registry that detects HTTP/2 / ALPN / GOAWAY / RST_STREAM /
//!    TLS framing errors and transparently falls back to an HTTP/1.1-only client.
//! 3. **Timed Pause & Auto-Wake (`off_until`)**: UNIX-second pause timestamp for
//!    providers and upstream keys; automatically resumes once `now >= off_until`.
//! 4. **Cascading Gateway Loop Guard (`Via` / `X-Pony-Hops`)**: detects both
//!    direct/indirect self-loops (`ponyllm/<node_id>` in `Via`) and excessive
//!    hop counts (`X-Pony-Hops >= max_hops`), returning HTTP 508 Loop Detected.

use dashmap::DashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Default maximum cascading gateway hops before rejecting with HTTP 508.
pub const DEFAULT_MAX_HOPS: u32 = 8;

/// Default TTL for remembering that a host requires HTTP/1.1 fallback.
pub const DEFAULT_HTTP1_FALLBACK_TTL: Duration = Duration::from_secs(600);

/// Base cooldown duration for a failing backup/primary base URL.
const BASE_URL_COOLDOWN_SECS: u64 = 30;
/// Maximum cooldown duration for a failing base URL (8 minutes).
const MAX_URL_COOLDOWN_SECS: u64 = 480;
/// Upper bound on forwarded `Via` header length to prevent header-bloat attacks.
const MAX_VIA_HEADER_LEN: usize = 2048;

/// Current UTC UNIX timestamp in seconds (signed, for `off_until` comparisons).
pub fn now_unix_secs_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Returns `true` if a provider or upstream key is currently paused via `off_until`.
/// Automatically returns `false` (auto-wakes) once `now_secs >= off_until`.
pub fn is_off_until_active(off_until: Option<i64>, now_secs: i64) -> bool {
    match off_until {
        Some(ts) if ts > 0 => now_secs < ts,
        _ => false,
    }
}

/// Rewrite `original_full_url` by replacing its `primary_base_url` prefix with
/// `replacement_base_url`, preserving any endpoint path & query suffix.
pub fn rewrite_url_with_base(
    original_full_url: &str,
    primary_base_url: &str,
    replacement_base_url: &str,
) -> String {
    let orig = original_full_url.trim();
    let prim = primary_base_url.trim().trim_end_matches('/');
    let repl = replacement_base_url.trim().trim_end_matches('/');

    if prim.is_empty() || repl.is_empty() {
        return orig.to_string();
    }

    if let Some(rest) = orig.strip_prefix(prim) {
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') {
            return format!("{repl}{rest}");
        }
    }

    // Fallback: parse URLs; ONLY rewrite when orig shares scheme/host/port with
    // primary_base_url and orig_path starts with prim_path at a segment boundary
    // (never corrupt explicit endpoint overrides targeting a different host/path).
    if let (Ok(orig_u), Ok(prim_u), Ok(repl_u)) = (
        reqwest::Url::parse(orig),
        reqwest::Url::parse(prim),
        reqwest::Url::parse(repl),
    ) {
        let same_origin = orig_u.scheme().eq_ignore_ascii_case(prim_u.scheme())
            && orig_u.host_str().map(|h| h.to_ascii_lowercase())
                == prim_u.host_str().map(|h| h.to_ascii_lowercase())
            && orig_u.port_or_known_default() == prim_u.port_or_known_default();
        if same_origin {
            let orig_path = orig_u.path();
            let prim_path = prim_u.path().trim_end_matches('/');
            if let Some(suffix) = orig_path.strip_prefix(prim_path) {
                if suffix.is_empty() || suffix.starts_with('/') {
                    let mut combined = format!(
                        "{}{}",
                        repl_u.as_str().trim_end_matches('/'),
                        suffix
                    );
                    if let Some(q) = orig_u.query() {
                        combined.push('?');
                        combined.push_str(q);
                    }
                    return combined;
                }
            }
        }
    }

    orig.to_string()
}

#[derive(Debug, Clone)]
struct UrlHealthState {
    consecutive_failures: u32,
    unhealthy_until: Option<Instant>,
}

/// Tracks per-base-URL transport health for multi-base-URL provider failover.
#[derive(Debug, Default)]
pub struct BaseUrlHealthTracker {
    states: DashMap<String, UrlHealthState>,
}

impl BaseUrlHealthTracker {
    pub fn new() -> Self {
        Self {
            states: DashMap::new(),
        }
    }

    fn normalize(base_url: &str) -> String {
        base_url.trim().trim_end_matches('/').to_string()
    }

    /// Returns `true` if `base_url` is currently cooling down after transport failures.
    pub fn is_unhealthy(&self, base_url: &str) -> bool {
        self.is_unhealthy_at(base_url, Instant::now())
    }

    pub fn is_unhealthy_at(&self, base_url: &str, now: Instant) -> bool {
        let key = Self::normalize(base_url);
        if let Some(entry) = self.states.get(&key) {
            if let Some(until) = entry.unhealthy_until {
                return now < until;
            }
        }
        false
    }

    /// Record a transport/5xx failure on `base_url`, applying exponential cooldown.
    pub fn record_failure(&self, base_url: &str) {
        self.record_failure_at(base_url, Instant::now());
    }

    pub fn record_failure_at(&self, base_url: &str, now: Instant) {
        if self.states.len() > 256 {
            self.states.retain(|_, st| st.unhealthy_until.is_some_and(|u| now < u));
        }
        if self.states.len() >= 2048 {
            return;
        }
        let key = Self::normalize(base_url);
        let mut entry = self.states.entry(key).or_insert_with(|| UrlHealthState {
            consecutive_failures: 0,
            unhealthy_until: None,
        });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let exp = (entry.consecutive_failures - 1).min(4);
        let cooldown = (BASE_URL_COOLDOWN_SECS << exp).min(MAX_URL_COOLDOWN_SECS);
        entry.unhealthy_until = Some(now + Duration::from_secs(cooldown));
    }

    /// Record a successful response from `base_url`, clearing any failure streak.
    pub fn record_success(&self, base_url: &str) {
        let key = Self::normalize(base_url);
        self.states.remove(&key);
    }

    /// Produce an ordered list of `(base_url, full_request_url)` pairs for a
    /// provider's `[primary_base_url, ...fallback_base_urls]`:
    /// - Healthy URLs come first in configured order;
    /// - Cooling-down URLs trail at the end as last-resort fallback so a
    ///   transient simultaneous flap never produces zero candidates.
    pub fn ordered_candidates(
        &self,
        primary_base_url: &str,
        fallback_base_urls: &[String],
        original_full_url: &str,
    ) -> Vec<(String, String)> {
        self.ordered_candidates_at(
            primary_base_url,
            fallback_base_urls,
            original_full_url,
            Instant::now(),
        )
    }

    pub fn ordered_candidates_at(
        &self,
        primary_base_url: &str,
        fallback_base_urls: &[String],
        original_full_url: &str,
        now: Instant,
    ) -> Vec<(String, String)> {
        let mut unique_bases: Vec<String> = Vec::with_capacity(1 + fallback_base_urls.len());
        let prim_norm = Self::normalize(primary_base_url);
        if !prim_norm.is_empty() {
            unique_bases.push(prim_norm.clone());
        }
        for fb in fallback_base_urls {
            let norm = Self::normalize(fb);
            if !norm.is_empty() && !unique_bases.contains(&norm) {
                unique_bases.push(norm);
            }
        }
        if unique_bases.is_empty() {
            return vec![(String::new(), original_full_url.to_string())];
        }

        let mut healthy = Vec::new();
        let mut cooling = Vec::new();
        for base in unique_bases {
            let full = if base == prim_norm {
                original_full_url.to_string()
            } else {
                rewrite_url_with_base(original_full_url, primary_base_url, &base)
            };
            if self.is_unhealthy_at(&base, now) {
                cooling.push((base, full));
            } else {
                healthy.push((base, full));
            }
        }
        healthy.extend(cooling);
        healthy
    }
}

/// Extract canonical `host:port` key from a URL for HTTP/1.1 fallback tracking.
pub fn extract_host_port(raw_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default().unwrap_or(443);
    Some(format!("{host}:{port}"))
}

/// Per-host TTL registry for automatic HTTP/2 -> HTTP/1.1 downgrade on H2/TLS errors.
#[derive(Debug)]
pub struct Http1FallbackRegistry {
    hosts: DashMap<String, Instant>,
    ttl: Duration,
}

impl Default for Http1FallbackRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_HTTP1_FALLBACK_TTL)
    }
}

impl Http1FallbackRegistry {
    pub fn new(ttl: Duration) -> Self {
        Self {
            hosts: DashMap::new(),
            ttl,
        }
    }

    /// Returns `true` if requests to `raw_url`'s host should use the HTTP/1.1-only client.
    pub fn should_use_http1(&self, raw_url: &str) -> bool {
        self.should_use_http1_at(raw_url, Instant::now())
    }

    pub fn should_use_http1_at(&self, raw_url: &str, now: Instant) -> bool {
        let Some(host_key) = extract_host_port(raw_url) else {
            return false;
        };
        if let Some(entry) = self.hosts.get(&host_key) {
            if now < *entry {
                return true;
            }
            drop(entry);
            self.hosts.remove(&host_key);
        }
        false
    }

    /// Mark `raw_url`'s host as requiring HTTP/1.1 fallback for `self.ttl`.
    pub fn mark_http1_fallback(&self, raw_url: &str) {
        self.mark_http1_fallback_at(raw_url, Instant::now());
    }

    pub fn mark_http1_fallback_at(&self, raw_url: &str, now: Instant) {
        if self.hosts.len() > 256 {
            self.hosts.retain(|_, expiry| now < *expiry);
        }
        if self.hosts.len() >= 2048 {
            return;
        }
        if let Some(host_key) = extract_host_port(raw_url) {
            self.hosts.insert(host_key, now + self.ttl);
        }
    }

    /// Clear HTTP/1.1 pinning for `raw_url`'s host.
    pub fn clear_host(&self, raw_url: &str) {
        if let Some(host_key) = extract_host_port(raw_url) {
            self.hosts.remove(&host_key);
        }
    }
}

/// Returns `true` when an error message indicates an HTTP/2 framing, stream-reset,
/// GOAWAY, ALPN, or TLS transport anomaly that warrants automatic HTTP/1.1 downgrade.
pub fn is_h2_or_tls_downgrade_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("h2_tls_downgrade:")
        || lower.contains("http2")
        || lower.contains("h2 ")
        || lower.contains("h2:")
        || lower.contains("goaway")
        || lower.contains("rst_stream")
        || lower.contains("protocol_error")
        || lower.contains("stream error")
        || lower.contains("stream reset")
        || lower.contains("frame size")
        || lower.contains("alpn")
        || lower.contains("tls handshake")
        || lower.contains("unexpected eof")
        || lower.contains("connection reset by peer")
}

/// Inspect a `reqwest::Error` (including its full source chain) to decide whether
/// retrying over an HTTP/1.1-only client is warranted.
pub fn is_h2_or_tls_downgrade_error(err: &reqwest::Error) -> bool {
    if is_h2_or_tls_downgrade_message(&err.to_string()) {
        return true;
    }
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        if is_h2_or_tls_downgrade_message(&s.to_string()) {
            return true;
        }
        source = s.source();
    }
    false
}

/// Error returned when cascading gateway loop protection trips (HTTP 508 Loop Detected).
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("gateway loop detected: {reason}")]
pub struct LoopDetectedError {
    pub reason: String,
    pub hops: u32,
    pub node_id: String,
}

/// Validated outbound `Via` and `X-Pony-Hops` values to forward upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopGuardForwardHeaders {
    pub via: String,
    pub hops: u32,
}

/// Check incoming `Via` and `X-Pony-Hops` headers for cascading gateway loops
/// and compute the next-hop headers to stamp on outbound upstream requests.
///
/// Rejects when:
/// 1. `Via` already contains this gateway's own `ponyllm/<node_id>` token (self-loop), OR
/// 2. `X-Pony-Hops` is malformed or `>= max_hops` (hop-count exceeded).
pub fn check_and_advance_loop_headers(
    incoming_via: Option<&str>,
    incoming_hops: Option<&str>,
    gateway_node_id: &str,
    max_hops: u32,
) -> Result<LoopGuardForwardHeaders, LoopDetectedError> {
    let effective_max = max_hops.max(1);
    let own_token = format!("ponyllm/{gateway_node_id}");

    // 1. Parse X-Pony-Hops (fail closed on non-numeric garbage).
    let current_hops: u32 = match incoming_hops.map(str::trim).filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => match raw.parse::<u32>() {
            Ok(v) => v,
            Err(_) => {
                return Err(LoopDetectedError {
                    reason: format!("malformed X-Pony-Hops header '{raw}'"),
                    hops: effective_max,
                    node_id: gateway_node_id.to_string(),
                });
            }
        },
    };

    if current_hops >= effective_max {
        return Err(LoopDetectedError {
            reason: format!(
                "X-Pony-Hops ({current_hops}) reached maximum allowed hops ({effective_max})"
            ),
            hops: current_hops,
            node_id: gateway_node_id.to_string(),
        });
    }

    // 2. Inspect incoming Via tokens for self-loop (`ponyllm/<node_id>`).
    let trimmed_via = incoming_via.map(str::trim).unwrap_or("");
    if !trimmed_via.is_empty() {
        for segment in trimmed_via.split(',') {
            // Split on whitespace and RFC 9110 comment delimiters `(` `)` so
            // `ponyllm/node-a(proxy)` or `(ponyllm/node-a)` cannot evade matching.
            for part in segment.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
                if !part.is_empty() && part.eq_ignore_ascii_case(&own_token) {
                    return Err(LoopDetectedError {
                        reason: format!(
                            "Via header already contains this gateway node '{own_token}'"
                        ),
                        hops: current_hops,
                        node_id: gateway_node_id.to_string(),
                    });
                }
            }
        }
    }

    let hop_entry = format!("1.1 {own_token}");
    let next_via = if trimmed_via.is_empty() {
        hop_entry
    } else if trimmed_via.len() + 2 + hop_entry.len() <= MAX_VIA_HEADER_LEN {
        format!("{trimmed_via}, {hop_entry}")
    } else {
        // Fail closed instead of silently wiping prior gateway loop history.
        return Err(LoopDetectedError {
            reason: format!(
                "Via header exceeded maximum allowed length ({MAX_VIA_HEADER_LEN} bytes)"
            ),
            hops: current_hops,
            node_id: gateway_node_id.to_string(),
        });
    };

    Ok(LoopGuardForwardHeaders {
        via: next_via,
        hops: current_hops.saturating_add(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rewrite_url_with_base_preserves_endpoint_and_query() {
        let orig = "https://primary.example.com/v1/chat/completions?api-version=2025";
        let out = rewrite_url_with_base(
            orig,
            "https://primary.example.com/v1",
            "https://backup.example.org/v1/",
        );
        assert_eq!(
            out,
            "https://backup.example.org/v1/chat/completions?api-version=2025"
        );
    }

    #[test]
    fn test_base_url_health_failover_and_recovery() {
        let tracker = BaseUrlHealthTracker::new();
        let now = Instant::now();
        let prim = "https://a.example.com/v1";
        let backups = vec![
            "https://b.example.com/v1".to_string(),
            "https://c.example.com/v1".to_string(),
        ];
        let full = "https://a.example.com/v1/chat/completions";

        // Initially primary is first
        let order0 = tracker.ordered_candidates_at(prim, &backups, full, now);
        assert_eq!(order0[0].1, "https://a.example.com/v1/chat/completions");
        assert_eq!(order0[1].1, "https://b.example.com/v1/chat/completions");

        // Primary fails -> b becomes first, a moves to tail
        tracker.record_failure_at(prim, now);
        let order1 = tracker.ordered_candidates_at(prim, &backups, full, now + Duration::from_secs(5));
        assert_eq!(order1[0].1, "https://b.example.com/v1/chat/completions");
        assert_eq!(order1[1].1, "https://c.example.com/v1/chat/completions");
        assert_eq!(order1[2].1, "https://a.example.com/v1/chat/completions");

        // After 31s cooldown expires -> primary is healthy again
        let order2 = tracker.ordered_candidates_at(prim, &backups, full, now + Duration::from_secs(31));
        assert_eq!(order2[0].1, "https://a.example.com/v1/chat/completions");
    }

    #[test]
    fn test_http1_fallback_registry_ttl_and_detection() {
        let reg = Http1FallbackRegistry::new(Duration::from_secs(60));
        let now = Instant::now();
        let url = "https://api.example.com/v1/chat/completions";

        assert!(!reg.should_use_http1_at(url, now));
        reg.mark_http1_fallback_at(url, now);
        assert!(reg.should_use_http1_at(url, now + Duration::from_secs(10)));
        assert!(reg.should_use_http1_at(
            "https://api.example.com/v1/messages",
            now + Duration::from_secs(10)
        ));
        assert!(!reg.should_use_http1_at(url, now + Duration::from_secs(61)));

        assert!(is_h2_or_tls_downgrade_message("http2 error: GOAWAY received"));
        assert!(is_h2_or_tls_downgrade_message("stream error: RST_STREAM"));
        assert!(is_h2_or_tls_downgrade_message("TLS handshake eof"));
        assert!(!is_h2_or_tls_downgrade_message("401 Unauthorized"));
    }

    #[test]
    fn test_off_until_auto_wake() {
        assert!(!is_off_until_active(None, 1000));
        assert!(!is_off_until_active(Some(0), 1000));
        assert!(is_off_until_active(Some(2000), 1500));
        assert!(!is_off_until_active(Some(2000), 2000));
        assert!(!is_off_until_active(Some(2000), 2001));
    }

    #[test]
    fn test_loop_guard_self_loop_and_max_hops() {
        // Fresh request -> hops 0 -> 1, Via stamped
        let ok1 = check_and_advance_loop_headers(None, None, "node-aaa", 4).unwrap();
        assert_eq!(ok1.hops, 1);
        assert_eq!(ok1.via, "1.1 ponyllm/node-aaa");

        // Second gateway node-bbb -> hops 1 -> 2, Via appended
        let ok2 = check_and_advance_loop_headers(
            Some(&ok1.via),
            Some(&ok1.hops.to_string()),
            "node-bbb",
            4,
        )
        .unwrap();
        assert_eq!(ok2.hops, 2);
        assert_eq!(ok2.via, "1.1 ponyllm/node-aaa, 1.1 ponyllm/node-bbb");

        // Loop back to node-aaa -> 508 self-loop detected!
        let err_self = check_and_advance_loop_headers(
            Some(&ok2.via),
            Some(&ok2.hops.to_string()),
            "node-aaa",
            4,
        )
        .unwrap_err();
        assert!(err_self.reason.contains("ponyllm/node-aaa"));

        // Hop limit reached -> 508 detected!
        let err_hops = check_and_advance_loop_headers(
            Some("1.1 ponyllm/other"),
            Some("4"),
            "node-ccc",
            4,
        )
        .unwrap_err();
        assert!(err_hops.reason.contains("maximum allowed hops"));
    }
}
