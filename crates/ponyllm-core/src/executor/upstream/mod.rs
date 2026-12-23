use crate::error::{CoreError, GatewayErrorKind, Result};
use crate::pool::{ApiKeyEntry, EgressEntry, EgressPool, KeyPool, PoolErrorType};
use crate::telemetry::{GatewayEvent, StageTimings};
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};


mod classify;
pub mod retry_rules;
pub use retry_rules::{RetryCodeDecision, RetryPolicyConfig};
use retry_rules::{pool_failover_backoff, transient_retry_delay};
mod client;
mod upload_stall;
pub use upload_stall::{wrap_upload_body, UploadStallWatch, DEFAULT_UPLOAD_STALL_TIMEOUT};
mod session_zen;
#[cfg(test)]
mod tests;

pub use classify::*;
pub use client::*;
pub use session_zen::*;

/// Hard timeout for one egress recovery probe (NFR baseline:
/// `external_call_timeout_ms = 3000`): a probe that cannot get response
/// headers within 3s is a failed probe — cooldown kept, fail-fast preserved,
/// no hang (`2026-10-22-egress-cooldown-selfheal`).
const EGRESS_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Derive the provider base from a normalized protocol endpoint so the
/// recovery probe targets `GET {base_url}/models` (contract C7). The executor
/// only receives the normalized endpoint (`{base}/v1/chat/completions`,
/// `{base}/v1/responses`, `{base}/v1/messages`, `{base}/systemone`), so the
/// base is recovered by stripping the protocol leaf. `None` when the endpoint
/// matches no known shape — the caller keeps fail-fast (no probe target).
fn probe_base_from_endpoint(endpoint: &str) -> Option<String> {
    let trimmed = endpoint.trim_end_matches('/');
    for leaf in [
        "/v1/chat/completions",
        "/chat/completions",
        "/v1/responses",
        "/responses",
        "/v1/messages",
        "/messages",
        "/systemone",
    ] {
        if let Some(base) = trimmed.strip_suffix(leaf) {
            return Some(base.to_string());
        }
    }
    None
}

/// Failure category for one egress recovery probe — surfaced as the
/// structured `egress_recovery_probe` event's `reason` field
/// (`status="failed"`) so operators can distinguish a probe timeout from an
/// upstream refusal, a malformed body, or a wire failure (`2026-10-22`-egress-
/// cooldown-selfheal, L3-P review).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailureKind {
    /// 3s NFR hard timeout fired (no response / stalled body within budget).
    Timeout,
    /// Response arrived with a non-2xx status.
    Non200,
    /// HTTP 200 with an empty or non-JSON body (adversarial A2).
    MalformedBody,
    /// Transport/wire failure on send or body read.
    Network,
}

impl ProbeFailureKind {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Non200 => "non_200",
            Self::MalformedBody => "malformed_body",
            Self::Network => "network",
        }
    }
}

/// One upstream attempt outcome inside an executor retry loop.
///
/// Emitted for every try (key selection, header build, HTTP status, network),
/// so the gateway can record per-attempt forensic frames instead of only the
/// aggregated `last_error` string.
#[derive(Debug, Clone)]
pub struct AttemptEvent {
    pub provider: String,
    pub key_id: String,
    pub attempt: u32,
    pub status_code: Option<u16>,
    pub kind: GatewayErrorKind,
    /// Short human-readable summary (safe for the frame `error` field).
    pub summary: String,
    /// Upstream response body when available (goes to `response_snippet`).
    pub detail: Option<String>,
    pub latency: Duration,
}

/// Opt-in observer for [`UpstreamExecutor`] attempts.
/// Kept as a plain sync callback to avoid holding locks across `.await`.
pub type AttemptObserver = Arc<dyn Fn(AttemptEvent) + Send + Sync>;

/// Single-append event sink for the observability pipeline.
/// The closure captures the bus + request context; the executor only supplies
/// the [`GatewayEvent`]. Replaces per-call-site collector writes.
pub type EventSink = Arc<dyn Fn(GatewayEvent) + Send + Sync>;

/// Request-scoped context carried by the sink: request start for elapsed math,
/// a shared stage-timings slot filled as the attempt progresses.
#[derive(Clone)]
pub struct EventSinkCtx {
    pub request_id: String,
    pub endpoint: String,
    pub provider: String,
    /// Client-requested model (raw virtual name); survives into attempt frames.
    pub model: Option<String>,
    pub start: Instant,
    pub stages: Arc<Mutex<StageTimings>>,
    pub request_snippet: Option<String>,
}

impl EventSinkCtx {
    pub fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

#[derive(Clone)]
pub struct UpstreamExecutor {
    pub pool: Arc<KeyPool>,
    pub client: reqwest::Client,
    pub max_retries: usize,
    observer_provider: Option<String>,
    observer: Option<AttemptObserver>,
    sink_ctx: Option<EventSinkCtx>,
    sink: Option<EventSink>,
    /// Session id forwarded as `x-opencode-session` (+ affinity aliases).
    /// Resolved once per gateway request so every key retry shares it.
    session_id: String,
    /// Client label forwarded as `x-opencode-client`.
    client_label: String,
    /// Zen scope gate (see [`is_opencode_zen_target`]): only zen targets
    /// get the session headers. Defaults to off so non-zen upstreams keep
    /// byte-identical wire headers to before.
    opencode_zen: bool,
    /// gemini-app2api scope gate (see [`is_gemini_app2api_target`]): only
    /// app2api targets receive the `x-session-id` identity header. Defaults
    /// to off so every other upstream keeps byte-identical wire headers.
    gemini_app2api: bool,
    /// Explicit downstream app2api session id (validated by
    /// [`resolve_app2api_downstream_session`]). `None` means the caller sent
    /// no usable header, so `build_headers` derives a stable id from the body.
    downstream_session: Option<String>,
    systemone: bool,
    /// Gemini Developer API scope: static key sent as `x-goog-api-key`
    /// (instead of Bearer + `x-api-key`). Routes set this from the resolved
    /// `UpstreamProtocol::Gemini`.
    gemini: bool,
    /// Resolved short-window budget (provider default merged with the model
    /// override) plumbed by the routes. `None` = budget dimension disabled
    /// (legacy unlimited behavior). Feeds both the budget-filtered key
    /// selection and the window-exhaustion wait/Retry-After.
    rate_limits: Option<crate::pool::RateLimits>,
    /// Optional TTFB timeout budget for upstream calls.
    /// `Some(duration)` enforces response headers arrive within `duration`.
    /// `None` disables TTFB guard (call bounded only by total timeout).
    ttfb_timeout: Option<Duration>,
    /// Optional request-level pre-commit wall-clock deadline shared across all
    /// attempts inside this executor. Bounds each attempt's TTFB timeout to the
    /// remaining budget and aborts retries once exhausted.
    pre_commit_deadline: Option<tokio::time::Instant>,
    /// When `true` (FIX-1), attempt 0 inside this executor keeps `ttfb_timeout`
    /// verbatim so a slow-but-healthy first attempt is not truncated by
    /// `budget / targets.len()`; subsequent retries are still bounded by
    /// `pre_commit_deadline`.
    preserve_first_attempt_ttfb: bool,
    /// Cross-call key exclusion (R2): key ids the outer empty-STOP retry loop
    /// already tried. Pre-seeds `attempted_keys` in the stream executors so a
    /// Priority pool cannot re-select the same key across retries.
    excluded_keys: Vec<String>,
    /// Optional preferred/pinned key id: when specified, key selection attempts
    /// to lock to this specific key (e.g. for per-account in-place retries).
    pinned_key: Option<String>,
    /// Optional egress pool: per-attempt exit-IP rotation (contract
    /// `2026-10-07-egress-pool-contract`). `None` = legacy single-proxy
    /// semantics — the executor behavior is byte-identical to before.
    /// When `Some`, every attempt selects one exit via
    /// [`EgressPool::select_egress`]; `direct` entries dial on the base
    /// `client`, proxy entries dial on the per-URL client from
    /// `egress_clients`. A quota-exhaustion 429 cools only that exit.
    egress_pool: Option<Arc<EgressPool>>,
    /// Per-proxy-URL upstream clients aligned with `egress_pool` entries
    /// (built by the server with the same timeouts as the base client).
    /// `Some` only when `egress_pool` is `Some`.
    egress_clients: Option<HashMap<String, reqwest::Client>>,
    retry_policy: RetryPolicyConfig,
    /// Primary base URL for rewriting into `fallback_base_urls` on transport failover.
    primary_base_url: Option<String>,
    /// Ordered backup base URLs for multi-base-URL failover on transport/5xx errors.
    fallback_base_urls: Vec<String>,
    /// Shared per-base-URL health tracker (exponential cooldown + auto-recovery).
    base_url_health: Option<Arc<crate::transport_resilience::BaseUrlHealthTracker>>,
    /// Optional HTTP/1.1-only client for transparent H2/TLS downgrade retries.
    http1_client: Option<reqwest::Client>,
    /// Shared per-host HTTP/1.1 fallback TTL registry.
    http1_fallback: Option<Arc<crate::transport_resilience::Http1FallbackRegistry>>,
    /// Optional outbound `Via` header value for cascading gateway loop detection.
    outbound_via: Option<String>,
    /// Optional outbound `X-Pony-Hops` counter for cascading gateway loop detection.
    outbound_hops: Option<u32>,
    /// Safe custom headers injected by data-plane middleware (`on_provider`).
    extra_headers: Vec<(String, String)>,
}

impl std::fmt::Debug for UpstreamExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamExecutor")
            .field("pool", &self.pool)
            .field("max_retries", &self.max_retries)
            .field("observer_provider", &self.observer_provider)
            .field("has_observer", &self.observer.is_some())
            .finish()
    }
}

/// Gateway-owned User-Agent advertised to upstreams (not a generic SDK name).
/// OpenCode Go requires callers to identify with their own agent string for
/// abuse monitoring; the reqwest default would be flagged as generic.
pub fn summarize_attempt_failures(kinds: &[GatewayErrorKind]) -> String {
    if kinds.is_empty() {
        return String::new();
    }
    let mut network_timeout = 0;
    let mut quota_exhausted = 0;
    let mut rate_limited = 0;
    let mut auth_invalid = 0;
    let mut lock_contention = 0;
    let mut other = 0;

    for k in kinds {
        match k {
            GatewayErrorKind::UpstreamUnavailable => network_timeout += 1,
            GatewayErrorKind::LockContention => lock_contention += 1,
            GatewayErrorKind::QuotaExhausted => quota_exhausted += 1,
            GatewayErrorKind::RateLimitExceeded { .. } => rate_limited += 1,
            GatewayErrorKind::AuthInvalid => auth_invalid += 1,
            _ => other += 1,
        }
    }

    let mut parts = Vec::new();
    if network_timeout > 0 {
        parts.push(format!("{} timeout/network", network_timeout));
    }
    if lock_contention > 0 {
        parts.push(format!("{} lock busy/contention", lock_contention));
    }
    if quota_exhausted > 0 {
        parts.push(format!("{} quota exhausted", quota_exhausted));
    }
    if rate_limited > 0 {
        parts.push(format!("{} rate limited", rate_limited));
    }
    if auth_invalid > 0 {
        parts.push(format!("{} auth invalid", auth_invalid));
    }
    if other > 0 {
        parts.push(format!("{} other error", other));
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!(" (failures: {})", parts.join(", "))
    }
}

pub fn ponyllm_user_agent() -> String {
    format!("ponyllm/{}", env!("CARGO_PKG_VERSION"))
}

/// Downstream session headers accepted as the upstream `x-opencode-session`
/// source, in priority order. `opencode` itself sends `x-opencode-session`
/// for opencode providers and `x-session-affinity`/`X-Session-Id` otherwise;
/// `x-pony-session` lets non-opencode coding tools pin a stable conversation.
pub const SESSION_HEADER_PRIORITY: &[&str] = &[
    "x-opencode-session",
    "x-pony-session",
    "x-session-affinity",
    "x-session-id",
];

/// 32 lowercase hex chars (128 random bits). Built from an existing v4 UUID —
/// `uuid` is already a dependency, so the official client's id shapes below
/// need no new crate.
fn random_hex_32() -> String {
    uuid::Uuid::new_v4().as_simple().to_string()
}

/// Process-stable OpenCode project id: `prj_` + 32 lowercase hex, generated on
/// first use and cached for the lifetime of the process (CONTRACT-v1 C2 —
/// the official client sends one stable project id per process, not per
/// request).
fn zen_project_id() -> &'static str {
    static PROJECT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PROJECT_ID.get_or_init(|| format!("prj_{}", random_hex_32()))
}

/// Generate a gateway-side session id used when the downstream client sent
/// none. Passes the upstream `MissingSessionID` gate; per-conversation
/// stability still requires the downstream to send one of
/// [`SESSION_HEADER_PRIORITY`].
///
/// The OpenCode Zen gate does **not** accept an arbitrary 26-char alphanumeric
/// suffix: it requires `^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$` — the first 12 chars
/// must be lowercase hex (the real client puts a millisecond clock plus a
/// counter there, as hex); only the trailing 14 may be base62. Same
/// payload/IP/key receipts: 12 hex + 14 base62 → HTTP 200; 12 hex + 14 `A` →
/// HTTP 200; 26 base62 whose leading 12 are not all hex → HTTP 403
/// FreeTierError. Retry attempts within one request keep the same session id.
pub fn new_upstream_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};

    const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    const HEX_PREFIX_LEN: usize = 12;
    const SUFFIX_LEN: usize = 14;
    // Distinguishes ids minted inside the same millisecond: the ms clock has
    // 42 significant bits, so shifting it left by 6 stays inside the 48-bit
    // (12 hex) prefix budget and leaves 6 bits of sequence.
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let mut s = String::with_capacity(30);
    s.push_str("ses_");

    // 12 lowercase hex: low 48 bits of the millisecond clock shifted left by 6
    // plus a per-process sequence — mirrors the real client's `hex(ms) +
    // counter` prefix instead of uniformly random base62 (which lands non-hex
    // chars in the first 12 and is rejected with 403).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed) & 0x3f;
    let prefix = ((now_ms << 6) | seq) & 0x0000_FFFF_FFFF_FFFF;
    let prefix = format!("{prefix:0width$x}", width = HEX_PREFIX_LEN);
    debug_assert_eq!(prefix.len(), HEX_PREFIX_LEN);
    s.push_str(&prefix);

    // 14 base62 chars, one UUID byte per char.
    let suffix = uuid::Uuid::new_v4();
    for byte in suffix.as_bytes().iter().take(SUFFIX_LEN) {
        s.push(BASE62[(*byte as usize) % BASE62.len()] as char);
    }
    s
}

fn clean_session_value(value: &HeaderValue) -> Option<String> {
    let trimmed = value.to_str().ok()?.trim();
    if !is_valid_zen_session_format(trimmed) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Validate whether a session string matches the OpenCode upstream requirement:
/// `^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$` (30 chars total) — a 12-char lowercase
/// hex prefix followed by 14 alphanumeric (base62) chars. The prefix is
/// load-bearing: a 26-char suffix whose first 12 chars are not all lowercase
/// hex is rejected upstream with HTTP 403 FreeTierError even when every char is
/// alphanumeric. Everything else — the 64-hex shape, uppercase or non-hex in
/// the prefix, `ses-` separators, UUIDs, blank/whitespace values — is rejected
/// so `clean_session_value` drops it and the caller falls back to a freshly
/// generated id.
pub fn is_valid_zen_session_format(s: &str) -> bool {
    let rest = match s.strip_prefix("ses_") {
        Some(rest) => rest.as_bytes(),
        None => return false,
    };
    if rest.len() != 26 {
        return false;
    }
    let (prefix, suffix) = rest.split_at(12);
    prefix
        .iter()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        && suffix.iter().all(|b| b.is_ascii_alphanumeric())
}

/// Upper bound for the transparent pool-wait on full window exhaustion.
///
/// Far smaller than the downstream DSH stream idle timeout (~300s), so a
/// gateway that holds the request while the pool's per-minute window breathes
/// never trips the client's stream timeout. Beyond this bound the gateway
/// gives up and answers 429 + honest Retry-After instead.
pub const DEFAULT_POOL_WAIT_MAX: Duration = Duration::from_secs(90);

/// Per-attempt short-window meter guard: admits the attempt into the key's
/// window AND in-flight/concurrency slot at construction, then releases the
/// slot and settles token usage exactly once at drop, whatever the exit path
/// (success return / failover continue / terminal error).
///
/// Request/token accounting is split to close the RPM TOCTOU: the request is
/// counted at admission (`record_attempt(0)`, so a concurrent select on the
/// same key immediately sees the consumed RPM slot) while `tokens` is filled
/// by the JSON success path from the upstream `usage` and settled via
/// [`ShortWindowMeter::add_tokens`] (token-only, no extra request). The stream
/// path has no usage at this layer (routes record tokens via `record_tokens`
/// into the long-window tracker), so it stays `tokens = 0` — RPM and
/// concurrency are still accurately accounted for every attempt.
struct AttemptMeterGuard<'a> {
    meter: &'a crate::pool::meter::ShortWindowMeter,
    /// Token usage reported by THIS attempt (0 = request-only accounting).
    tokens: u64,
}

impl<'a> AttemptMeterGuard<'a> {
    /// Admit one attempt: count the request into the window now (RPM slot
    /// consumed immediately — no admission-to-settlement gap) and take the
    /// key's in-flight/concurrency slot.
    fn admit(meter: &'a crate::pool::meter::ShortWindowMeter) -> Self {
        meter.record_attempt(0);
        meter.in_flight_inc();
        Self { meter, tokens: 0 }
    }
}

impl Drop for AttemptMeterGuard<'_> {
    fn drop(&mut self) {
        self.meter.in_flight_dec();
        if self.tokens > 0 {
            self.meter.add_tokens(self.tokens);
        }
    }
}

/// Best-effort token count from an upstream JSON success body, across the
/// common wire shapes (OpenAI chat/responses `usage.total_tokens`,
/// Anthropic `usage.input_tokens`+`output_tokens`, prompt/completion split).
/// `0` when the shape is unrecognized or absent.
fn extract_response_tokens(body: &Value) -> u64 {
    let Some(usage) = body.get("usage") else {
        return 0;
    };
    if let Some(t) = usage.get("total_tokens").and_then(Value::as_u64) {
        return t;
    }
    let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        _ => None,
    };
    if let Some(t) = sum(
        usage.get("input_tokens").and_then(Value::as_u64),
        usage.get("output_tokens").and_then(Value::as_u64),
    ) {
        return t;
    }
    if let Some(t) = sum(
        usage.get("prompt_tokens").and_then(Value::as_u64),
        usage.get("completion_tokens").and_then(Value::as_u64),
    ) {
        return t;
    }
    0
}


impl UpstreamExecutor {
    pub fn new(pool: Arc<KeyPool>, max_retries: usize) -> Self {
        Self::with_client(pool, create_upstream_http_client(), max_retries)
    }

    pub fn with_client(pool: Arc<KeyPool>, client: reqwest::Client, max_retries: usize) -> Self {
        Self {
            pool,
            client,
            max_retries,
            observer_provider: None,
            observer: None,
            sink_ctx: None,
            sink: None,
            // Defense in depth: even callers that never saw downstream
            // headers still satisfy the upstream MissingSessionID gate
            // once they opt into the zen scope below.
            session_id: new_upstream_session_id(),
            client_label: "ponyllm".to_string(),
            opencode_zen: false,
            gemini_app2api: false,
            downstream_session: None,
            systemone: false,
            gemini: false,
            rate_limits: None,
            ttfb_timeout: Some(DEFAULT_UPSTREAM_TTFB_TIMEOUT),
            pre_commit_deadline: None,
            preserve_first_attempt_ttfb: false,
            excluded_keys: Vec::new(),
            pinned_key: None,
            egress_pool: None,
            egress_clients: None,
            retry_policy: RetryPolicyConfig::default(),
            primary_base_url: None,
            fallback_base_urls: Vec::new(),
            base_url_health: None,
            http1_client: None,
            http1_fallback: None,
            outbound_via: None,
            outbound_hops: None,
            extra_headers: Vec::new(),
        }
    }

    /// Attach safe extra upstream headers produced by data-plane middleware (`on_provider`).
    pub fn with_extra_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// Configure backup base URLs and a shared health tracker for multi-base-URL failover.
    pub fn with_fallback_base_urls(
        mut self,
        primary_base_url: impl Into<String>,
        fallback_base_urls: Vec<String>,
        tracker: Arc<crate::transport_resilience::BaseUrlHealthTracker>,
    ) -> Self {
        self.primary_base_url = Some(primary_base_url.into());
        self.fallback_base_urls = fallback_base_urls;
        self.base_url_health = Some(tracker);
        self
    }

    /// Configure an HTTP/1.1-only fallback client and per-host TTL registry for
    /// automatic HTTP/2 / TLS error downgrade.
    pub fn with_http1_fallback(
        mut self,
        http1_client: reqwest::Client,
        registry: Arc<crate::transport_resilience::Http1FallbackRegistry>,
    ) -> Self {
        self.http1_client = Some(http1_client);
        self.http1_fallback = Some(registry);
        self
    }

    /// Stamp outbound `Via` and `X-Pony-Hops` headers on upstream requests for
    /// cascading gateway loop protection.
    pub fn with_loop_guard_headers(mut self, via: String, hops: u32) -> Self {
        self.outbound_via = Some(via);
        self.outbound_hops = Some(hops);
        self
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicyConfig) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Adopt an egress pool for per-attempt exit-IP rotation. `clients` maps
    /// each proxy URL present in the pool to an upstream client built with
    /// the same timeout as the base client; direct entries reuse the base
    /// `client`. Pass `None`/`None` to keep the legacy single-proxy behavior.
    pub fn with_egress(
        mut self,
        pool: Option<Arc<EgressPool>>,
        clients: Option<HashMap<String, reqwest::Client>>,
    ) -> Self {
        self.egress_pool = pool;
        self.egress_clients = clients;
        self
    }

    /// Pin key selection to a specific key id (e.g. for single-account in-place retry).
    pub fn with_pinned_key(mut self, key_id: Option<String>) -> Self {
        self.pinned_key = key_id;
        self
    }

    /// Pre-exclude key ids from selection (R2): the outer Antigravity
    /// empty-STOP retry loop passes keys it already tried so this executor's
    /// stream calls fail over to fresh keys instead of re-selecting them.
    pub fn with_excluded_keys(mut self, excluded: &[String]) -> Self {
        self.excluded_keys = excluded.to_vec();
        self
    }

    /// Adopt the resolved short-window budget (provider + model `rate_limits`)
    /// for budget-filtered key selection and window-exhaustion handling.
    /// `None` keeps the legacy unlimited behavior.
    pub fn with_rate_limits(mut self, limits: Option<crate::pool::RateLimits>) -> Self {
        self.rate_limits = limits;
        self
    }

    /// Opt into the opencode zen session treatment for this executor.
    /// Routes compute the flag with [`is_opencode_zen_target`] from the
    /// resolved provider + target URL; everything else stays untouched.
    pub fn with_opencode_zen(mut self, enabled: bool) -> Self {
        self.opencode_zen = enabled;
        self
    }

    /// Opt into the gemini-app2api `x-session-id` treatment for this
    /// executor. Routes compute the flag with [`is_gemini_app2api_target`]
    /// from the resolved provider + target URL; everything else stays
    /// untouched. Only app2api uses this header for account affinity and
    /// continuation cache partitioning.
    pub fn with_gemini_app2api(mut self, enabled: bool) -> Self {
        self.gemini_app2api = enabled;
        self
    }

    pub fn with_systemone(mut self, enabled: bool) -> Self {
        self.systemone = enabled;
        self
    }

    /// Use Gemini Developer API authentication (`x-goog-api-key`) instead of
    /// the legacy Bearer + `x-api-key` pair. Routes set this from the resolved
    /// `UpstreamProtocol::Gemini`.
    pub fn with_gemini(mut self, enabled: bool) -> Self {
        self.gemini = enabled;
        self
    }

    /// Adopt an explicit TTFB timeout budget for upstream calls.
    /// `Some(duration)` enforces that response headers arrive within `duration`.
    /// `None` disables the TTFB guard (upstream call only bounded by total timeout).
    pub fn with_ttfb_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.ttfb_timeout = timeout;
        self
    }

    /// Enforce a request-level pre-commit wall-clock deadline across all
    /// attempts inside this executor (borrowed from magpie's groupBudget cap).
    pub fn with_pre_commit_deadline(mut self, deadline: Option<tokio::time::Instant>) -> Self {
        self.pre_commit_deadline = deadline;
        self
    }

    /// Preserve configured `ttfb_timeout` verbatim on `attempt == 0` (FIX-1)
    /// while still enforcing `pre_commit_deadline` on retries.
    pub fn with_preserve_first_attempt_ttfb(mut self, preserve: bool) -> Self {
        self.preserve_first_attempt_ttfb = preserve;
        self
    }

    fn remaining_pre_commit_budget(&self) -> Option<Duration> {
        self.pre_commit_deadline
            .map(|d| d.saturating_duration_since(tokio::time::Instant::now()))
    }

    /// Adopt downstream session identity for upstream routing/caching.
    /// Extracts `x-opencode-session` (or affinity aliases) once, so every
    /// per-key retry inside this executor reuses the same session instead of
    /// churning one id per attempt.
    pub fn with_downstream_headers(mut self, downstream: &HeaderMap) -> Self {
        self.session_id = resolve_upstream_session(downstream);
        self.client_label = resolve_upstream_client(downstream);
        self.downstream_session = resolve_app2api_downstream_session(downstream);
        self
    }

    /// Send one upstream request guarded by the TTFB budget: the response
    /// headers must arrive within [`self.ttfb_timeout`] or the
    /// attempt is judged dead. The reqwest client itself still owns the
    /// larger *total* budget (20 min default) that covers the whole body
    /// stream; this guard only cuts the "provider never answered" case short
    /// so failover happens in seconds, not minutes. If `self.ttfb_timeout` is None,
    /// the TTFB guard is disabled and the request is only bounded by the client total timeout.
    async fn send_guarded(
        &self,
        req: reqwest::RequestBuilder,
        attempt: usize,
        upload_watch: Option<UploadStallWatch>,
    ) -> std::result::Result<reqwest::Response, String> {
        let keep_first_ttfb = attempt == 0 && self.preserve_first_attempt_ttfb;
        let remaining = self.remaining_pre_commit_budget();
        if !keep_first_ttfb {
            if let Some(rem) = remaining {
                if rem.is_zero() {
                    return Err(
                        "pre-commit wall-clock deadline exhausted before upstream send".to_string(),
                    );
                }
            }
        }
        let effective_timeout = if keep_first_ttfb {
            self.ttfb_timeout
        } else {
            match (self.ttfb_timeout, remaining) {
                (Some(t), Some(rem)) => Some(t.min(rem)),
                (Some(t), None) => Some(t),
                (None, Some(rem)) => Some(rem),
                (None, None) => None,
            }
        };
        let send_fut = async {
            let map_reqwest_err = |e: reqwest::Error| {
                if crate::transport_resilience::is_h2_or_tls_downgrade_error(&e) {
                    format!("h2_tls_downgrade: {e}")
                } else {
                    e.to_string()
                }
            };
            if let Some(watch) = upload_watch {
                tokio::select! {
                    res = req.send() => res.map_err(map_reqwest_err),
                    stall_msg = watch.wait_for_stall(DEFAULT_UPLOAD_STALL_TIMEOUT) => Err(stall_msg),
                }
            } else {
                req.send().await.map_err(map_reqwest_err)
            }
        };
        if let Some(timeout) = effective_timeout {
            match tokio::time::timeout(timeout, send_fut).await {
                Ok(res) => res,
                Err(_elapsed) => Err(format!(
                    "upstream TTFB timeout after {:?} (no response headers)",
                    timeout
                )),
            }
        } else {
            send_fut.await
        }
    }

    /// Send a POST request with:
    /// 1. Multi-base-URL failover (`fallback_base_urls` + `BaseUrlHealthTracker`),
    /// 2. Automatic HTTP/2 -> HTTP/1.1 downgrade (`Http1FallbackRegistry` + `http1_client`)
    ///    when a host trips H2/TLS framing errors or is pinned to HTTP/1.1.
    async fn send_with_transport_resilience(
        &self,
        base_client: &reqwest::Client,
        use_http1_fallback_client: bool,
        primary_url: &str,
        headers: &HeaderMap,
        serialized_body: &[u8],
        attempt: usize,
    ) -> std::result::Result<reqwest::Response, String> {
        let candidates: Vec<(String, String)> = match (&self.primary_base_url, &self.base_url_health) {
            (Some(prim), Some(tracker)) if !self.fallback_base_urls.is_empty() => {
                tracker.ordered_candidates(prim, &self.fallback_base_urls, primary_url)
            }
            _ => vec![(
                self.primary_base_url.clone().unwrap_or_default(),
                primary_url.to_string(),
            )],
        };

        let total_candidates = candidates.len();
        let mut last_err = String::new();

        for (idx, (cand_base, cand_url)) in candidates.into_iter().enumerate() {
            let has_more_candidates = idx + 1 < total_candidates;
            let pinned_h1 = use_http1_fallback_client
                && self.http1_client.is_some()
                && self
                    .http1_fallback
                    .as_ref()
                    .is_some_and(|reg| reg.should_use_http1(&cand_url));

            let active_client = if pinned_h1 {
                self.http1_client.as_ref().unwrap_or(base_client)
            } else {
                base_client
            };

            // `build_headers` already inserts CONTENT_TYPE once; force-overwrite
            // it here instead of appending a second copy. Strict upstreams
            // (DeepSeek) reject duplicate Content-Type headers with HTTP 415.
            let mut request_headers = headers.clone();
            request_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

            let (body, watch) = wrap_upload_body(serialized_body.to_vec());
            let req = active_client
                .post(&cand_url)
                .headers(request_headers.clone())
                .header(reqwest::header::CONTENT_LENGTH, serialized_body.len())
                .body(body);

            let effective_attempt = if idx == 0 { attempt } else { attempt.max(1) };
            let mut send_res = self.send_guarded(req, effective_attempt, watch).await;

            // Automatic HTTP/2 -> HTTP/1.1 downgrade retry on H2/TLS transport errors
            if let Err(ref err_str) = send_res {
                if use_http1_fallback_client
                    && !pinned_h1
                    && crate::transport_resilience::is_h2_or_tls_downgrade_message(err_str)
                {
                    if let Some(ref h1_client) = self.http1_client {
                        if let Some(ref reg) = self.http1_fallback {
                            reg.mark_http1_fallback(&cand_url);
                        }
                        tracing::warn!(
                            url = %cand_url,
                            error = %err_str,
                            "HTTP/2 or TLS transport error detected; retrying over HTTP/1.1-only client"
                        );
                        let (retry_body, retry_watch) = wrap_upload_body(serialized_body.to_vec());
                        let retry_req = h1_client
                            .post(&cand_url)
                            .headers(request_headers.clone())
                            .header(reqwest::header::CONTENT_LENGTH, serialized_body.len())
                            .body(retry_body);
                        send_res = self.send_guarded(retry_req, attempt.max(1), retry_watch).await;
                    }
                }
            }

            match send_res {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let is_gateway_5xx = matches!(status, 502 | 503 | 504 | 520..=529);
                    if is_gateway_5xx && has_more_candidates {
                        if let Some(ref tracker) = self.base_url_health {
                            if !cand_base.is_empty() {
                                tracker.record_failure(&cand_base);
                            }
                        }
                        tracing::warn!(
                            failed_base = %cand_base,
                            status,
                            "Upstream base URL returned gateway 5xx; failing over to next backup base URL"
                        );
                        continue;
                    }
                    if let Some(ref tracker) = self.base_url_health {
                        if !cand_base.is_empty() {
                            tracker.record_success(&cand_base);
                        }
                    }
                    return Ok(resp);
                }
                Err(err_str) => {
                    if err_str.contains("pre-commit wall-clock deadline exhausted") {
                        return Err(err_str);
                    }
                    if let Some(ref tracker) = self.base_url_health {
                        if !cand_base.is_empty() {
                            tracker.record_failure(&cand_base);
                        }
                    }
                    last_err = err_str;
                    if has_more_candidates {
                        tracing::warn!(
                            failed_base = %cand_base,
                            error = %last_err,
                            "Upstream base URL transport error; failing over to next backup base URL"
                        );
                        continue;
                    }
                    return Err(last_err);
                }
            }
        }

        Err(last_err)
    }

    /// C1/C2/C3/C7: one recovery probe on the shortest-cooling exit when the
    /// pool is fully cooling — the executor-side half of egress self-heal
    /// (contract `2026-10-22-egress-cooldown-selfheal`).
    ///
    /// Walks the SAME exit (per-proxy client, C6) toward `GET {base}/models`
    /// (C7) under a 3s hard timeout (NFR). Returns `Some(entry)` only when the
    /// probe is HTTP 200 with a non-empty, valid-JSON body (C2 → the exit's
    /// cooldown is cleared and the caller re-selects on the normal path).
    /// Every other outcome — non-200, malformed/empty body (A2), timeout
    /// (A1), network error — keeps the cooldown, returns `None` (fail-fast
    /// preserved) and emits the structured `egress_recovery_probe` event with
    /// `status="failed"` and a `reason` category (timeout | non_200 |
    /// malformed_body | network, L3-P review) — still no panic and no URL /
    /// response-body / key material in the log. The probe never records an
    /// upstream error on the key (C9) and never counts toward the attempt
    /// budget (C3).
    async fn egress_recovery_probe(&self, endpoint: &str) -> Option<Arc<EgressEntry>> {
        // F4 (L3-A review): endpoint→base derivation happens BEFORE any slot
        // claim — an endpoint that cannot reverse-derive a probe base must not
        // consume the per-exit throttle slot (no white-burned throttle).
        let Some(base) = probe_base_from_endpoint(endpoint) else {
            return None;
        };
        let probe_url = format!("{base}/models");
        let eg_pool = self.egress_pool.as_ref()?;
        let entry = eg_pool.recovery_probe_candidate()?;
        // C6 (same-exit dial): direct entries use the base client; proxy
        // entries MUST dial the per-URL client. F5 (L3-A review): a proxy
        // entry whose URL has no `egress_clients` mapping is explicitly
        // rejected — never silently degraded to the base client (that would
        // probe a DIFFERENT exit IP and could wrongly unlock this exit).
        let client = match entry.url.as_deref() {
            None => &self.client,
            Some(u) => match self.egress_clients.as_ref().and_then(|cs| cs.get(u)) {
                Some(c) => c,
                None => {
                    tracing::warn!(
                        provider = %self.pool.provider,
                        egress = %entry.id,
                        "egress recovery probe rejected: proxy exit has no per-URL client mapping"
                    );
                    return None;
                }
            },
        };
        // C4: the candidate claim already atomically reserved the throttle
        // slot; re-align the clock to the actual probe fire time (the probe is
        // now guaranteed to fire — base derived, same-exit client resolved).
        eg_pool.record_probe_attempt(&entry.id);
        // F1 (L3-A/L3-B review): the 3s hard timeout wraps the WHOLE probe —
        // send, body read AND JSON parse — so a 200-heads-then-stalled body
        // can never pin this call past EGRESS_PROBE_TIMEOUT. The probe returns
        // a [`ProbeFailureKind`] so the failure event below can distinguish
        // timeout / non-200 / malformed body / network (L3-P review).
        let probe = async {
            let resp = match client.get(&probe_url).send().await {
                Ok(r) => r,
                Err(_) => return Err(ProbeFailureKind::Network),
            };
            if !resp.status().is_success() {
                // Non-200: cooldown kept, fail-fast.
                return Err(ProbeFailureKind::Non200);
            }
            let body = match resp.text().await {
                Ok(b) => b,
                Err(_) => return Err(ProbeFailureKind::Network),
            };
            if body.trim().is_empty() || serde_json::from_str::<Value>(&body).is_err() {
                // A2: a 200 with an empty / non-JSON body is a MALFORMED probe
                // → treated as failure (cooldown kept, fail-fast).
                return Err(ProbeFailureKind::MalformedBody);
            }
            Ok(())
        };
        // L3-P review: every probe failure emits the structured
        // `egress_recovery_probe` event with status="failed" and a reason
        // category — same event name / field shape as the success event
        // (egress.rs `record_probe_success`), no URL raw / response body /
        // key material (only the exit id, which is not a credential).
        let emit_failure = |kind: ProbeFailureKind, entry: &EgressEntry| {
            tracing::warn!(
                provider = %self.pool.provider,
                egress = %entry.id,
                status = "failed",
                reason = kind.as_str(),
                cooldown_remaining_secs = entry
                    .cooldown_remaining()
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                "egress_recovery_probe"
            );
        };
        match tokio::time::timeout(EGRESS_PROBE_TIMEOUT, probe).await {
            Ok(Ok(())) => {
                eg_pool.record_probe_success(&entry.id);
                Some(entry)
            }
            Ok(Err(kind)) => {
                emit_failure(kind, &entry);
                None
            }
            Err(_elapsed) => {
                emit_failure(ProbeFailureKind::Timeout, &entry);
                None
            }
        }
    }

    /// Transparent pool-wait hook for full-pool exhaustion.
    ///
    /// Called when `select_key_excluding_with_limits` can no longer produce a
    /// key. The transparent hold is **budget-driven only**: with no
    /// `rate_limits` configured (`None`, legacy), a full-pool `NoAvailableKey`
    /// is pure cooldown and must fail fast so cross-provider failover is not
    /// delayed by a hold of up to [`DEFAULT_POOL_WAIT_MAX`]. With a budget
    /// configured, when the exhaustion is *window-shaped* (per-minute/quota/
    /// cooldown — recoverable by waiting; see
    /// [`KeyPool::exhausted_by_window_with_limits`]) and not balance/auth,
    /// hold the request for at most [`DEFAULT_POOL_WAIT_MAX`] until the pool's
    /// earliest refill/unlock ([`KeyPool::window_refill_in_with_limits`]), then
    /// allow exactly one fresh rescue pass (`attempted_keys` cleared,
    /// `pool_wait_done` set so the loop cannot spin). When the needed wait
    /// exceeds the cap — or the exhaustion is not window-shaped (all keys
    /// permanently disabled) — return `false` so the caller fails immediately
    /// with 429 + honest Retry-After.
    ///
    /// Returns `true` when the caller should `continue` the retry loop after
    /// a bounded sleep.
    async fn maybe_window_wait(
        &self,
        pool_wait_done: &mut bool,
        attempted_keys: &mut Vec<String>,
        balance_exhausted: bool,
    ) -> bool {
        if balance_exhausted || *pool_wait_done {
            return false;
        }
        // Only budget-driven exhaustion is waitable. With `rate_limits = None`
        // (pure cooldown / unconfigured budget) keep the legacy fail-fast:
        // a hold here would delay cross-provider failover up to
        // DEFAULT_POOL_WAIT_MAX for a state that only cooldown expiry fixes.
        if self.rate_limits.is_none() {
            return false;
        }
        // Only window/cooldown exhaustion is waitable; an all-disabled
        // (auth) pool reports false here and fails immediately.
        if !self
            .pool
            .exhausted_by_window_with_limits(self.rate_limits.as_ref())
        {
            return false;
        }
        let hold = self
            .pool
            .window_refill_in_with_limits(self.rate_limits.as_ref())
            .or_else(|| self.pool.earliest_unlock());
        let Some(hold) = hold else {
            // No key can ever refill (all disabled): fail immediately.
            return false;
        };
        if hold > DEFAULT_POOL_WAIT_MAX {
            return false;
        }
        tracing::info!(
            provider = %self.pool.provider,
            hold_ms = hold.as_millis(),
            wait_max_ms = DEFAULT_POOL_WAIT_MAX.as_millis(),
            "pool window-exhausted: transparent wait then single rescue retry"
        );
        tokio::time::sleep(hold).await;
        *pool_wait_done = true;
        attempted_keys.clear();
        attempted_keys.extend(self.excluded_keys.clone());
        true
    }

    /// Attach an opt-in event sink. Emits `KeySelected`, `UpstreamHeaders`
    /// and `UpstreamAttemptFailed` on the same paths as the attempt observer.
    pub fn with_event_sink(mut self, ctx: EventSinkCtx, sink: EventSink) -> Self {
        self.sink_ctx = Some(ctx);
        self.sink = Some(sink);
        self
    }

    /// Attach an opt-in per-attempt observer. `new` behavior is unchanged.
    pub fn with_attempt_observer(
        mut self,
        provider: impl Into<String>,
        observer: AttemptObserver,
    ) -> Self {
        self.observer_provider = Some(provider.into());
        self.observer = Some(observer);
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_attempt(
        &self,
        key_id: &str,
        attempt: u32,
        status_code: Option<u16>,
        kind: GatewayErrorKind,
        summary: String,
        detail: Option<String>,
        latency: Duration,
    ) {
        if let (Some(provider), Some(observer)) =
            (self.observer_provider.as_deref(), self.observer.as_ref())
        {
            observer(AttemptEvent {
                provider: provider.to_string(),
                key_id: key_id.to_string(),
                attempt,
                status_code,
                kind,
                summary,
                detail,
                latency,
            });
        }
    }

    fn emit_sink(&self, event: GatewayEvent) {
        if let Some(sink) = self.sink.as_ref() {
            sink(event);
        }
    }

    /// Emit to both the legacy attempt observer and the event sink.
    /// State attaches only one of them; the sink path carries
    /// `failover`/`kind_name` computed once via `GatewayErrorKind`.
    /// 7-arg shape mirrors the established `emit_attempt` reporter below.
    #[allow(clippy::too_many_arguments)]
    fn emit_both(
        &self,
        key_id: &str,
        attempt: u32,
        status_code: Option<u16>,
        kind: GatewayErrorKind,
        summary: String,
        detail: Option<String>,
        latency: Duration,
    ) {
        self.emit_attempt(
            key_id,
            attempt,
            status_code,
            kind.clone(),
            summary.clone(),
            detail.clone(),
            latency,
        );
        self.emit_failure(
            key_id,
            attempt,
            status_code,
            &kind,
            &summary,
            detail,
            latency,
        );
    }

    /// Sink half of [`Self::emit_both`]: same established shape.
    #[allow(clippy::too_many_arguments)]
    fn emit_failure(
        &self,
        key_id: &str,
        attempt: u32,
        status_code: Option<u16>,
        kind: &GatewayErrorKind,
        summary: &str,
        detail: Option<String>,
        latency: Duration,
    ) {
        self.emit_sink(GatewayEvent::UpstreamAttemptFailed {
            key_id: key_id.to_string(),
            attempt,
            status_code,
            kind: kind.kind_name().to_string(),
            failover: kind.triggers_failover(),
            summary: summary.to_string(),
            detail,
            latency_ms: latency.as_secs_f64() * 1000.0,
            request_snippet: self
                .sink_ctx
                .as_ref()
                .and_then(|c| c.request_snippet.clone()),
        });
    }

    fn emit_headers(&self, key_id: &str, attempt: u32, ttfb: Duration) {
        let ttfb_ms = ttfb.as_secs_f64() * 1000.0;
        if let Some(ctx) = self.sink_ctx.as_ref() {
            let mut st = ctx.stages.lock();
            st.upstream_ttfb_ms = Some(ttfb_ms);
            // Default upstream_ttft_ms to upstream_ttfb_ms until first stream token arrives
            if st.upstream_ttft_ms.is_none() {
                st.upstream_ttft_ms = Some(ttfb_ms);
            }
        }
        self.emit_sink(GatewayEvent::UpstreamHeaders {
            key_id: key_id.to_string(),
            attempt,
            ttfb_ms,
        });
    }

    fn emit_key_selected(&self, key_id: &str, select_time: Duration) {
        self.emit_sink(GatewayEvent::KeySelected {
            key_id: key_id.to_string(),
            select_ms: select_time.as_secs_f64() * 1000.0,
        });
    }

    /// Stale-token recovery for an Antigravity 401 (P0-3): at most one
    /// forced refresh per key per request, then a same-key retry when the
    /// refresh heals the token. A 401 proves staleness better than the
    /// local expiry clock; killing the key without trying a refresh turns
    /// every routine token rotation into a burned credential.
    async fn recover_stale_antigravity_token(
        &self,
        key: &ApiKeyEntry,
        refreshed_keys: &mut Vec<String>,
    ) -> StaleTokenRecovery {
        if !key.is_antigravity() || refreshed_keys.contains(&key.id) {
            return StaleTokenRecovery::Passthrough;
        }
        refreshed_keys.push(key.id.clone());
        let Some(mgr) = key.antigravity_manager() else {
            return StaleTokenRecovery::Passthrough;
        };
        match mgr.force_refresh_token().await {
            Ok(_) => {
                tracing::info!(key_id = %key.id, "Antigravity 401 healed by forced refresh; retrying same key");
                StaleTokenRecovery::RetrySameKey
            }
            Err(CoreError::RefreshSkipped { .. }) => {
                // Another replica holds the refresh serialization lock: the
                // token is being refreshed (and persisted) right now.
                // Invalidate our stale in-memory token so subsequent calls don't reuse it.
                // Do NOT retry the same key immediately in this request with the stale token
                // (which would 401 again and falsely trip the Passthrough AuthInvalid death penalty),
                // and do NOT cool this healthy key. Fail over to other candidate keys with LockContention.
                mgr.invalidate_token();
                tracing::warn!(key_id = %key.id, "Antigravity forced refresh skipped (lock held by another replica); failing over to next candidate key");
                StaleTokenRecovery::Recorded(GatewayErrorKind::LockContention)
            }
            Err(CoreError::AuthInvalid { reason, .. }) => {
                // refresh_token burned (invalid_grant): permanent isolate,
                // still guarded by the pool mass-disable breaker.
                self.pool.record_error(
                    &key.id,
                    PoolErrorType::AuthInvalid {
                        reason: Some(reason.clone()),
                    },
                );
                tracing::warn!(key_id = %key.id, reason = %reason, "Antigravity refresh_token dead (invalid_grant)");
                StaleTokenRecovery::Recorded(GatewayErrorKind::AuthInvalid)
            }
            Err(e) => {
                // Transient refresh failure: cool, never burn.
                self.pool.record_error(&key.id, PoolErrorType::NetworkError);
                tracing::warn!(key_id = %key.id, error = %e, "Antigravity forced refresh transient failure");
                StaleTokenRecovery::Recorded(GatewayErrorKind::UpstreamUnavailable)
            }
        }
    }

    pub fn prepare_effective_body<'a>(
        key: &ApiKeyEntry,
        body: &'a Value,
    ) -> std::borrow::Cow<'a, Value> {
        if key.is_antigravity() {
            let mut patched: Option<Value> = None;
            if let Some(target_proj) = key.antigravity_manager().map(|m| m.project_id()) {
                if let Some(obj) = body.as_object() {
                    if obj.contains_key("project")
                        && obj.get("project").and_then(|v| v.as_str()) != Some(&target_proj)
                    {
                        let mut next = body.clone();
                        next["project"] = Value::String(target_proj);
                        patched = Some(next);
                    }
                }
            }
            // v6: the `requestId` HEADER is rewritten when the client value is
            // illegal — the BODY must be rewritten to the very same gateway id,
            // otherwise upstream observes two different ids for one request.
            // A non-string value (number / null / bool / array / object) is never
            // a usable id either, and is treated exactly like an illegal one.
            let illegal_client_id = body.get("requestId").is_some_and(|value| {
                value
                    .as_str()
                    .is_none_or(|id| !is_safe_antigravity_request_id(id))
            });
            if illegal_client_id {
                let mut next = patched.take().unwrap_or_else(|| body.clone());
                next["requestId"] = Value::String(generated_antigravity_request_id());
                patched = Some(next);
            }
            if let Some(next) = patched {
                return std::borrow::Cow::Owned(next);
            }
        }
        std::borrow::Cow::Borrowed(body)
    }

    /// Zen free-tier body gate: append opencode's agent tool set to
    /// `*-free` model requests so the Console free-tier check passes.
    /// Downstream tools are preserved; only the missing opencode names are
    /// appended, so the patch is idempotent across per-key retries. No-op
    /// outside the zen scope, for paid models, and once the tool set is
    /// already complete.
    fn inject_zen_free_tier_tools<'a>(
        &self,
        url: &str,
        body: std::borrow::Cow<'a, Value>,
    ) -> std::borrow::Cow<'a, Value> {
        // System One is already a native structured-decision wire and must stay
        // byte-for-byte opaque; the chat/responses free-tier tool gate does not
        // apply to `/systemone`.
        if !self.opencode_zen
            || url.to_ascii_lowercase().contains("/systemone")
            || !zen_body_requests_free_model(body.as_ref())
        {
            return body;
        }
        let missing = zen_missing_tool_names(body.as_ref());
        if missing.is_empty() {
            return body;
        }
        let wire = zen_tool_wire(url);
        let mut patched = body.into_owned();
        let Some(obj) = patched.as_object_mut() else {
            return std::borrow::Cow::Owned(patched);
        };
        let tools = obj
            .entry("tools".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = tools.as_array_mut() {
            for name in missing {
                arr.push(zen_stub_tool(name, wire));
            }
        }
        if wire == ZenToolWire::OpenAiChat && !obj.contains_key("tool_choice") {
            obj.insert("tool_choice".to_string(), Value::String("auto".to_string()));
        }
        std::borrow::Cow::Owned(patched)
    }

    async fn build_headers(&self, key: &ApiKeyEntry, body: Option<&Value>) -> Result<HeaderMap> {
        let mut headers = self.build_headers_inner(key, body).await?;
        if let Some(ref via) = self.outbound_via {
            if let Ok(val) = HeaderValue::from_str(via) {
                headers.insert(reqwest::header::VIA, val);
            }
        }
        if let Some(hops) = self.outbound_hops {
            if let Ok(val) = HeaderValue::from_str(&hops.to_string()) {
                headers.insert("x-pony-hops", val);
            }
        }
        for (name, val) in &self.extra_headers {
            if let (Ok(hn), Ok(hv)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(val),
            ) {
                let lower = hn.as_str();
                if !crate::middleware::FORBIDDEN_UPSTREAM_HEADERS.contains(&lower) {
                    headers.insert(hn, hv);
                }
            }
        }
        Ok(headers)
    }

    async fn build_headers_inner(&self, key: &ApiKeyEntry, body: Option<&Value>) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        if key.is_antigravity() {
            let token = key.resolve_token().await?;
            headers.insert(
                USER_AGENT,
                HeaderValue::from_static(crate::pool::ANTIGRAVITY_USER_AGENT),
            );
            headers.insert("requestType", HeaderValue::from_static("agent"));
            headers.insert(
                "x-goog-api-client",
                HeaderValue::from_static("gl-node/22.14.0 gdcl/1.1.24"),
            );
            headers.insert(
                reqwest::header::ACCEPT,
                HeaderValue::from_static("text/event-stream, application/json"),
            );
            let req_id = body
                .and_then(|b| b.get("requestId"))
                .and_then(|v| v.as_str())
                // N1: a client-controlled body value may only reach the header
                // when it is a short, charset-clean `agent/...` id; otherwise
                // the gateway generates one (header-injection / log-injection
                // defense). `prepare_effective_body` already rewrites an illegal
                // body value, so this filter is the defense-in-depth layer that
                // keeps header and body identical (v6).
                .filter(|candidate| is_safe_antigravity_request_id(candidate))
                .map(|s| s.to_string())
                .unwrap_or_else(generated_antigravity_request_id);
            if let Ok(val) = HeaderValue::from_str(&req_id) {
                headers.insert("requestId", val);
            }
            let bearer_val =
                HeaderValue::from_str(&format!("Bearer {}", token.trim())).map_err(|e| {
                    CoreError::Internal(format!(
                        "Invalid Antigravity bearer token for '{}': {}",
                        key.id, e
                    ))
                })?;
            headers.insert(AUTHORIZATION, bearer_val);
            return Ok(headers);
        }

        let clean_key = key.api_key.trim();
        if clean_key.is_empty() {
            return Err(CoreError::Internal(format!(
                "API key for '{}' is empty",
                key.id
            )));
        }

        // Gemini Developer API: the key travels in `x-goog-api-key`; sending a
        // Bearer / `x-api-key` / `anthropic-version` trio is at best noise and
        // at worst a conflicting credential to Google's gateway.
        if self.gemini {
            headers.insert(
                "x-goog-api-key",
                HeaderValue::from_str(clean_key).map_err(|e| {
                    CoreError::Internal(format!(
                        "Invalid characters in API key for '{}': {}",
                        key.id, e
                    ))
                })?,
            );
            headers.insert(
                reqwest::header::ACCEPT,
                HeaderValue::from_static("text/event-stream, application/json"),
            );
            return Ok(headers);
        }

        // systemone only needs Bearer + Zen client headers; do not send
        // Anthropic x-api-key or anthropic-version to a custom endpoint.
        if self.systemone {
            let bearer_val =
                HeaderValue::from_str(&format!("Bearer {}", clean_key)).map_err(|e| {
                    CoreError::Internal(format!(
                        "Invalid characters in API key for '{}': {}",
                        key.id, e
                    ))
                })?;
            headers.insert(AUTHORIZATION, bearer_val);
        } else {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            let bearer_val =
                HeaderValue::from_str(&format!("Bearer {}", clean_key)).map_err(|e| {
                    CoreError::Internal(format!(
                        "Invalid characters in API key for '{}': {}",
                        key.id, e
                    ))
                })?;
            headers.insert(AUTHORIZATION, bearer_val);
            let x_api_val = HeaderValue::from_str(clean_key).map_err(|e| {
                CoreError::Internal(format!(
                    "Invalid characters in API key for '{}': {}",
                    key.id, e
                ))
            })?;
            headers.insert("x-api-key", x_api_val);
        }

        // OpenCode zen routing gate: `x-opencode-session` is mandatory
        // (MissingSessionID 400 otherwise). The rest mirrors the official
        // client's wire header set (CONTRACT-v1 C2): session aliases,
        // process-stable project id and a per-attempt request id. Scoped to
        // zen only; every other upstream keeps its historical wire headers.
        if self.opencode_zen {
            let session_val = HeaderValue::from_str(&self.session_id)
                .map_err(|e| CoreError::Internal(format!("Invalid session id: {}", e)))?;
            headers.insert("x-opencode-session", session_val.clone());
            headers.insert("x-opencode-session-id", session_val.clone());
            headers.insert("x-session-affinity", session_val.clone());
            headers.insert("x-session-id", session_val.clone());
            // `X-Session-Id` normalizes to the same HeaderName as
            // `x-session-id` (HTTP header names are case-insensitive), so this
            // re-inserts the identical session value rather than discarding
            // it; the wire carries one line, as the official client does.
            headers.insert("X-Session-Id", session_val);
            let client_val = HeaderValue::from_str(&self.client_label)
                .map_err(|e| CoreError::Internal(format!("Invalid client label: {}", e)))?;
            headers.insert("x-opencode-client", client_val);
            // Process-stable project id: same value for every request this
            // process sends.
            let project_val = HeaderValue::from_str(zen_project_id())
                .map_err(|e| CoreError::Internal(format!("Invalid project id: {}", e)))?;
            headers.insert("x-opencode-project", project_val);
            // Per-upstream-attempt id: `build_headers` runs once per attempt,
            // so retries of the same request always carry a fresh value.
            let request_id = format!("req_{}", random_hex_32());
            let request_val = HeaderValue::from_str(&request_id)
                .map_err(|e| CoreError::Internal(format!("Invalid request id: {}", e)))?;
            headers.insert("x-opencode-request-id", request_val);
            // OpenCode zen endpoints require an official OpenCode client User-Agent
            // (FreeTierError otherwise for free models, e.g. >=1.18.0).
            let ua_str = "opencode/1.18.35 (Linux; x64)";
            let ua_val = HeaderValue::from_static(ua_str);
            headers.insert(USER_AGENT, ua_val);
        }

        // gemini-app2api routing gate: `x-session-id` carries the conversation
        // identity that pins one Google account (pool affinity) and partitions
        // the upstream continuation cache. An explicit downstream header wins;
        // otherwise derive a stable id from the body. `self.session_id` is
        // never forwarded here — it may be a randomly generated `ses_...`,
        // and a per-request random id would repartition the cache every turn.
        if self.gemini_app2api && !self.opencode_zen {
            let sess = self
                .downstream_session
                .clone()
                .or_else(|| body.and_then(derive_app2api_session_id));
            if let Some(s) = sess {
                let val = HeaderValue::from_str(&s).map_err(|e| {
                    CoreError::Internal(format!("Invalid app2api session id: {}", e))
                })?;
                headers.insert("x-session-id", val);
            }
        }

        Ok(headers)
    }

    /// Execute a JSON request with transparent automatic failover before response body starts
    pub async fn execute_json_request(&self, url: &str, body: &Value) -> Result<Value> {
        let (val, _key_id) = self.execute_json_request_with_key(url, body).await?;
        Ok(val)
    }

    /// Execute a JSON request with transparent automatic failover and return (response_val, winning_key_id)
    pub async fn execute_json_request_with_key(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<(Value, String)> {
        let mut last_error = String::new();
        let mut last_kind = GatewayErrorKind::Internal;
        let mut attempted_keys = self.excluded_keys.clone();
        let mut attempt_kinds = Vec::new();
        // Antigravity keys already force-refreshed once this request (P0-3
        // stale-token recovery): a second 401 on the same key is genuine.
        let mut refreshed_keys: Vec<String> = Vec::new();
        // 402 / balance-wording upstream body: waiting for a window cannot
        // fix an empty balance, so full-pool exhaustion must fail fast.
        let mut balance_exhausted = false;
        // Transparent-wait guard: at most one bounded hold on full pool
        // window exhaustion, so the rescue retry cannot spin forever.
        let mut pool_wait_done = false;
        // Circuit breaker: track consecutive network connection/transport failures
        // across distinct keys. If the physical wire/proxy is down, failing over
        // endlessly across all keys in the pool is futile and poisons healthy keys.
        let mut consecutive_network_failures = 0;

        let max_attempts = self.retry_policy.effective_max_attempts(self.max_retries, self.pool.total_key_count());

        for attempt in 0..max_attempts {
            if !(attempt == 0 && self.preserve_first_attempt_ttfb) {
                if let Some(rem) = self.remaining_pre_commit_budget() {
                if rem.is_zero() {
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    last_error = if last_error.is_empty() {
                        "Pre-commit wall-clock deadline exhausted before upstream attempt"
                            .to_string()
                    } else {
                        format!("Pre-commit wall-clock deadline exhausted: {}", last_error)
                    };
                    return Err(CoreError::AllRetriesFailed {
                        retries: attempt,
                        attempted_keys,
                        last_error,
                        kind: last_kind,
                    });
                }
                }
            }
            let attempt_start = Instant::now();
            let attempt_idx = attempt as u32;
            let select_start = Instant::now();
            let affinity_seed = body
                .get("messages")
                .and_then(|m| m.as_array())
                .and_then(|arr| arr.first())
                .and_then(|first| first.get("content").and_then(|c| c.as_str()))
                .and_then(crate::pool::hot_cache::PrefixFingerprint::compute)
                .map(|fp| fp.as_u64());
            // Family hint for 429 semantics only: selection no longer rejects
            // by probed family-exhaustion; the family ledger only records live
            // upstream 429 outcomes for later 429 classification.
            let quota_family = body
                .get("model")
                .and_then(|m| m.as_str())
                .and_then(crate::pool::entry::classify_quota_family);
            let key = match self.pool.select_key_with_affinity_for_family(
                affinity_seed,
                &attempted_keys,
                self.rate_limits.as_ref(),
                quota_family,
            ) {
                Ok(k) => k,
                Err(e) => {
                    // Full-pool exhaustion: when window-shaped (per-minute/quota,
                    // not balance/auth-disabled), transparently wait up to
                    // DEFAULT_POOL_WAIT_MAX then retry the pool once.
                    if self
                        .maybe_window_wait(
                            &mut pool_wait_done,
                            &mut attempted_keys,
                            balance_exhausted,
                        )
                        .await
                    {
                        continue;
                    }
                    // Honest failure kind after the rescue wait (review
                    // 2026-10-04): family/quota boundaries surface as
                    // QuotaExhausted; short-window budget exhaustion as
                    // RateLimitExceeded with the real refill hint — never the
                    // misleading generic Internal that downstream reads as
                    // "gateway did attempt upstream" (it did not, for these).
                    if attempt > 0 {
                        // Honest kind for pure transport or lock contention exhaustion: when every
                        // attempt died on the wire (UpstreamUnavailable) or hit cross-replica
                        // serialization lock contention (LockContention),
                        // a quota cooldown belonging to an UNTRIED key — or a
                        // family-exhaustion verdict left by another request —
                        // is not evidence that THIS request exhausted quota.
                        // Rewriting to QuotaExhausted projected upstream
                        // unreachability/lock contention as 429 quota_exhausted and tripped
                        // dsh's isQuotaExceededError.
                        // `AuthInvalid` joins that set for the same reason: a
                        // 403 account-death (ToS disable / validation) says the
                        // ACCOUNT is unusable, never that its quota ran out
                        // (ADR 2026-11-12-antigravity-tos-403-unmatched-collapses-to-quota-exhausted).
                        let no_quota_evidence = !attempt_kinds.is_empty()
                            && attempt_kinds.iter().all(|k| {
                                matches!(
                                    k,
                                    GatewayErrorKind::UpstreamUnavailable
                                        | GatewayErrorKind::LockContention
                                        | GatewayErrorKind::AuthInvalid
                                )
                            });
                        if !no_quota_evidence {
                            if self.pool.any_key_quota_cooldown()
                                || self.pool.any_key_family_exhausted_any()
                            {
                                last_kind = GatewayErrorKind::QuotaExhausted;
                            } else if self
                                .pool
                                .exhausted_by_window_with_limits(self.rate_limits.as_ref())
                            {
                                last_kind = GatewayErrorKind::RateLimitExceeded {
                                    retry_after: self
                                        .pool
                                        .window_refill_in_with_limits(self.rate_limits.as_ref()),
                                };
                            }
                        }
                    }
                    // First-attempt pool exhaustion surfaces structurally so
                    // callers never string-match on the aggregated message.
                    if attempt == 0 {
                        self.emit_both(
                            "",
                            attempt_idx,
                            None,
                            e.kind(),
                            e.to_string(),
                            None,
                            attempt_start.elapsed(),
                        );
                        return Err(e);
                    }
                    self.emit_both(
                        "",
                        attempt_idx,
                        None,
                        last_kind.clone(),
                        last_error.clone(),
                        None,
                        attempt_start.elapsed(),
                    );
                    let aggregated_error = format!(
                        "{}{}",
                        summarize_attempt_failures(&attempt_kinds),
                        if last_error.is_empty() {
                            String::new()
                        } else {
                            format!(": {}", last_error)
                        }
                    );
                    return Err(CoreError::AllRetriesFailed {
                        retries: attempt,
                        attempted_keys,
                        last_error: aggregated_error,
                        kind: last_kind,
                    });
                }
            };

            attempted_keys.push(key.id.clone());
            self.emit_key_selected(&key.id, select_start.elapsed());

            // Short-window metering: admit this attempt now — the request is
            // counted into the window immediately (RPM slot visible to the
            // next select; closes the admission-to-settlement TOCTOU) and the
            // key's in-flight/concurrency slot is taken. The drop-guard
            // releases the slot and settles `tokens` exactly once at the end
            // of this iteration (success return / failover continue / error).
            let mut attempt_meter = AttemptMeterGuard::admit(key.meter());

            let effective_body =
                self.inject_zen_free_tier_tools(url, Self::prepare_effective_body(&key, body));
            let headers = match self
                .build_headers(&key, Some(effective_body.as_ref()))
                .await
            {
                Ok(h) => h,
                Err(e) => {
                    // Antigravity token-resolution failures carry their own
                    // kind: dead credentials isolate, transient refresh
                    // faults only cool (P0-3).
                    // RefreshSkipped means cross-replica lock is currently held by another replica:
                    // do NOT cool this key as the key credential is healthy and being updated.
                    if !matches!(&e, CoreError::RefreshSkipped { .. }) {
                        let pool_err = match &e {
                            CoreError::AuthInvalid { reason, .. } => PoolErrorType::AuthInvalid {
                                reason: Some(reason.clone()),
                            },
                            _ if key.is_antigravity() => PoolErrorType::NetworkError,
                            _ => PoolErrorType::AuthInvalid { reason: None },
                        };
                        self.pool.record_error(&key.id, pool_err);
                    }
                    last_error = e.to_string();
                    last_kind = e.kind();
                    attempt_kinds.push(last_kind.clone());
                    self.emit_both(
                        &key.id,
                        attempt_idx,
                        None,
                        last_kind.clone(),
                        last_error.clone(),
                        None,
                        attempt_start.elapsed(),
                    );
                    continue;
                }
            };

            let mut egress_entry: Option<Arc<EgressEntry>> = None;
            let (selected_client, allow_h1_fallback) = match &self.egress_pool {
                None => (&self.client, true),
                Some(eg_pool) => match eg_pool.select_egress() {
                    Ok(entry) => {
                        let proxy_client = entry
                            .url
                            .as_deref()
                            .and_then(|u| self.egress_clients.as_ref().and_then(|cs| cs.get(u)));
                        let is_direct = proxy_client.is_none();
                        let client = proxy_client.unwrap_or(&self.client);
                        egress_entry = Some(entry);
                        (client, is_direct)
                    }
                    Err(e) => {
                        let reselect = if self.egress_recovery_probe(url).await.is_some() {
                            eg_pool.select_egress()
                        } else {
                            Err(e)
                        };
                        match reselect {
                            Ok(entry) => {
                                let proxy_client = entry
                                    .url
                                    .as_deref()
                                    .and_then(|u| {
                                        self.egress_clients
                                            .as_ref()
                                            .and_then(|cs| cs.get(u))
                                    });
                                let is_direct = proxy_client.is_none();
                                let client = proxy_client.unwrap_or(&self.client);
                                egress_entry = Some(entry);
                                (client, is_direct)
                            }
                            Err(e) => {
                                last_error = format!("No available egress for {}: {}", key.id, e);
                                last_kind = GatewayErrorKind::QuotaExhausted;
                                attempt_kinds.push(last_kind.clone());
                                self.emit_both(
                                    &key.id,
                                    attempt_idx,
                                    None,
                                    last_kind.clone(),
                                    last_error.clone(),
                                    None,
                                    attempt_start.elapsed(),
                                );
                                return Err(CoreError::AllRetriesFailed {
                                    retries: attempt,
                                    attempted_keys,
                                    last_error,
                                    kind: last_kind,
                                });
                            }
                        }
                    }
                },
            };

            let serialized_body = match serde_json::to_vec(effective_body.as_ref()) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return Err(CoreError::AllRetriesFailed {
                        retries: attempt,
                        attempted_keys,
                        last_error: format!("failed to serialize upstream request body: {e}"),
                        kind: GatewayErrorKind::UpstreamUnavailable,
                    });
                }
            };
            let resp = match self
                .send_with_transport_resilience(
                    selected_client,
                    allow_h1_fallback,
                    url,
                    &headers,
                    &serialized_body,
                    attempt,
                )
                .await {
                Ok(r) => r,
                Err(err_str) => {
                    if err_str.contains("pre-commit wall-clock deadline exhausted") {
                        last_error = err_str;
                        last_kind = GatewayErrorKind::UpstreamUnavailable;
                        attempt_kinds.push(last_kind.clone());
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt,
                            attempted_keys,
                            last_error,
                            kind: last_kind,
                        });
                    }
                    let is_ttfb_timeout = err_str.contains("upstream TTFB timeout");
                    let is_upload_stall = err_str.contains("request body stalled");
                    let is_transport_connect_err = is_network_transport_connect_error(&err_str);
                    last_error = format!("Network error with {}: {}", key.id, err_str);
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    attempt_kinds.push(last_kind.clone());

                    // Key state protection: pure transport/connect errors, TTFB timeouts,
                    // and HTTP/2 upload flow-control stalls record a transient failure without
                    // poisoning cooldown status. Only true wire/connect errors advance the
                    // network circuit breaker.
                    if is_transport_connect_err {
                        self.pool.record_transient_failure(&key.id);
                        consecutive_network_failures += 1;
                    } else if is_ttfb_timeout || is_upload_stall {
                        self.pool.record_transient_failure(&key.id);
                        consecutive_network_failures = 0;
                    } else {
                        self.pool.record_error(&key.id, PoolErrorType::NetworkError);
                        consecutive_network_failures = 0;
                    }

                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        eg_pool.record_transient_failure(&eg_entry.id);
                    }

                    // Network Circuit Breaker: if 3 consecutive attempts across distinct keys
                    // fail with wire/connection failures, abort failover storm immediately.
                    if consecutive_network_failures >= 3 && self.pool.total_key_count() > 1 {
                        tracing::warn!(
                            consecutive = consecutive_network_failures,
                            key_id = %key.id,
                            "Network connection circuit breaker tripped: aborting futile key failover"
                        );
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            None,
                            last_kind.clone(),
                            last_error.clone(),
                            None,
                            attempt_start.elapsed(),
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", last_error)
                            }
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt + 1,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }

                    if let Some(delay) =
                        transient_retry_delay(&self.pool, &key.id, attempt, max_attempts, None)
                    {
                        attempted_keys.retain(|id| id != &key.id);
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            None,
                            last_kind.clone(),
                            last_error.clone(),
                            None,
                            attempt_start.elapsed(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    self.emit_both(
                        &key.id,
                        attempt_idx,
                        None,
                        last_kind.clone(),
                        last_error.clone(),
                        None,
                        attempt_start.elapsed(),
                    );
                    continue;
                }
            };
            {
                let status = resp.status();
                if status.is_success() {
                    self.pool.record_success(&key.id);
                    self.emit_headers(&key.id, attempt_idx, attempt_start.elapsed());
                    const MAX_UPSTREAM_JSON_BYTES: usize = 4 * 1024 * 1024;
                    let bytes = resp.bytes().await?;
                    if bytes.len() > MAX_UPSTREAM_JSON_BYTES {
                        return Err(CoreError::Internal(
                            "upstream JSON response exceeds 4 MiB".to_string(),
                        ));
                    }
                    let json_val: Value = serde_json::from_slice(&bytes)?;
                    // Report usage into the short-window meter (TPM budget).
                    attempt_meter.tokens = extract_response_tokens(&json_val);
                    return Ok((json_val, key.id.clone()));
                }

                // Handle failover status codes
                let status_code = status.as_u16();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);

                // Error bodies are diagnostic only; cap before converting to
                // String so a hostile upstream cannot amplify memory/logs.
                const MAX_UPSTREAM_ERROR_BYTES: usize = 64 * 1024;
                let err_bytes = resp.bytes().await.unwrap_or_default();
                let err_body = String::from_utf8_lossy(
                    &err_bytes[..err_bytes.len().min(MAX_UPSTREAM_ERROR_BYTES)],
                )
                .to_string();
                last_error = format!("HTTP {} from {}: {}", status_code, key.id, err_body);

                let policy_decision = self.retry_policy.evaluate(status_code);
                if policy_decision == RetryCodeDecision::ForcePass {
                    self.emit_both(&key.id, attempt_idx, Some(status_code), GatewayErrorKind::ClientBadRequest, last_error.clone(), Some(err_body.clone()), attempt_start.elapsed());
                    return Err(CoreError::UpstreamStatusError { status, body: err_body });
                }
                if status_code == 429 {
                    // Balance-wording 429 (billing, not window): sets the
                    // fail-fast flag; the classification below is kept.
                    let balance_wording = is_balance_exhausted_body(&err_body);
                    if balance_wording {
                        balance_exhausted = true;
                    }
                    let (kind, pool_err) = classify_too_many_requests(&err_body, retry_after);
                    // Balance-wording 429 means the account balance is
                    // gone, not a sliding window closing: classify as
                    // quota so the boundary guard stops cross-provider
                    // failover instead of draining a second provider
                    // (bugfix 2026-10-02; mirrors the 403 balance path).
                    let (kind, pool_err) = if balance_wording {
                        (
                            GatewayErrorKind::QuotaExhausted,
                            PoolErrorType::QuotaExhausted { retry_after },
                        )
                    } else {
                        (kind, pool_err)
                    };
                    last_kind = kind;
                    attempt_kinds.push(last_kind.clone());
                    let transient_retry_after = match &pool_err {
                        PoolErrorType::RateLimit { retry_after } => *retry_after,
                        _ => None,
                    };
                    let is_quota = matches!(&pool_err, PoolErrorType::QuotaExhausted { .. });
                    let quota_reset = match &pool_err {
                        PoolErrorType::QuotaExhausted { retry_after } => *retry_after,
                        _ => None,
                    };
                    self.pool.record_error(&key.id, pool_err);
                    // Egress-level quota cooldown (contract
                    // 2026-10-07-egress-pool-contract): a quota-exhaustion
                    // 429 cools ONLY the offending exit for the advertised
                    // reset — body `Resets in` > `Retry-After` header >
                    // 900s default (record_quota_exhausted's internal
                    // fallback). Transient failures never cool an exit.
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        if is_quota {
                            let body_reset = parse_reset_duration(&err_body);
                            eg_pool
                                .record_quota_exhausted(&eg_entry.id, body_reset.or(retry_after));
                        }
                    }
                    // Family-scoped 429 writeback: an upstream quota reset
                    // records the family group's exhaustion immediately and
                    // is the ONLY source of family-ledger verdicts. The
                    // ledger is used for later 429 semantics + honest
                    // unlock hints, never for selection-time pre-rejection
                    // (ADR 2026-10-04-antigravity-group-quota-aware-scheduling).
                    if key.is_antigravity() {
                        if let (Some(fam), Some(reset)) = (quota_family, quota_reset) {
                            let reset_at = chrono::Utc::now()
                                + chrono::Duration::from_std(reset)
                                    .unwrap_or(chrono::Duration::hours(6));
                            key.set_family_quota_exhausted(fam, reset_at);
                        }
                    }
                    // zen 免费额度按出口 IP 记账：无出口池或仅单出口时其余 key
                    // 共享同一 IP 桶，继续跨 key 轮询只会放大 429/403（契约 C7，
                    // 2026-10-09；M2 扩展 2026-10-20 覆盖 pool len()<=1）。
                    if is_quota
                        && is_zen_free_usage_limit_body(&err_body)
                        && (self.egress_pool.is_none()
                            || self
                                .egress_pool
                                .as_ref()
                                .map(|p| p.len() <= 1)
                                .unwrap_or(true))
                    {
                        tracing::warn!(
                            key_id = %key.id,
                            provider = %self.observer_provider.as_deref().unwrap_or("unknown"),
                            egress_pool = false,
                            "zen free usage window exhausted on single egress: fast-failing without cross-key retry"
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() { String::new() } else { format!(": {}", last_error) }
                        );
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            Some(status_code),
                            last_kind.clone(),
                            last_error.clone(),
                            Some(err_body),
                            attempt_start.elapsed(),
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt + 1,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }
                    // Quota exhaustion closes the window: never retry the
                    // same key in-request, let the pool fail over / fail fast.
                    if !is_quota {
                        if let Some(delay) = transient_retry_delay(
                            &self.pool,
                            &key.id,
                            attempt,
                            max_attempts,
                            transient_retry_after,
                        ) {
                            attempted_keys.retain(|id| id != &key.id);
                            self.emit_both(
                                &key.id,
                                attempt_idx,
                                Some(status_code),
                                last_kind.clone(),
                                last_error.clone(),
                                Some(err_body),
                                attempt_start.elapsed(),
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    // Pool-level failover backoff: multi-key pools pause
                    // briefly before switching keys so a per-minute window
                    // shared across the account's keys is not swept in
                    // milliseconds (eliminates the observed 17-30× 429
                    // amplification on sense/deepseek-v4-flash).
                    if attempt + 1 < max_attempts {
                        if let Some(delay) = pool_failover_backoff(&self.pool) {
                            tokio::time::sleep(delay).await;
                        }
                    }
                } else if status_code == 401 {
                    match self
                        .recover_stale_antigravity_token(&key, &mut refreshed_keys)
                        .await
                    {
                        StaleTokenRecovery::RetrySameKey => {
                            attempted_keys.retain(|id| id != &key.id);
                            last_kind = GatewayErrorKind::AuthInvalid;
                            attempt_kinds.push(last_kind.clone());
                            self.emit_both(
                                &key.id,
                                attempt_idx,
                                Some(status_code),
                                last_kind.clone(),
                                last_error.clone(),
                                Some(err_body),
                                attempt_start.elapsed(),
                            );
                            continue;
                        }
                        StaleTokenRecovery::Recorded(kind) => {
                            last_kind = kind;
                            attempt_kinds.push(last_kind.clone());
                        }
                        StaleTokenRecovery::Passthrough => {
                            last_kind = GatewayErrorKind::AuthInvalid;
                            attempt_kinds.push(last_kind.clone());
                            self.pool
                                .record_error(&key.id, PoolErrorType::AuthInvalid { reason: None });
                        }
                    }
                } else if status_code == 403 {
                    // Balance-wording 403 (billing, not window): fail-fast
                    // flag only; the classification below is kept.
                    if is_balance_exhausted_body(&err_body) {
                        balance_exhausted = true;
                    }
                    let (kind, pool_err) = classify_forbidden(&err_body, retry_after);
                    last_kind = kind;
                    attempt_kinds.push(last_kind.clone());
                    // M1 (contract 2026-10-20-zen-403-hardening, v1.4 2026-10-21): an
                    // OpenCode zen free-tier gate 403 (`FreeTierError`) is a
                    // CLIENT-FINGERPRINT-level rejection (TLS/HTTP client
                    // fingerprint), not an exit-IP or key failure — same
                    // egress, same instant: official CLI (Bun) 200 vs rustls
                    // probe 403 even with a byte-identical ClientHello. With
                    // an egress pool, fast-fail immediately WITHOUT cooling
                    // the exit or the key (cooling would lock every exit/key
                    // 900s and keep the gateway dead after the upstream window
                    // recovers). Other 403s keep the legacy path untouched.
                    if matches!(last_kind, GatewayErrorKind::QuotaExhausted)
                        && is_zen_free_tier_gate_body(&err_body)
                        && self.egress_pool.is_some()
                    {
                        tracing::warn!(
                            key_id = %key.id,
                            provider = %self.observer_provider.as_deref().unwrap_or("unknown"),
                            egress_pool = true,
                            "zen free-tier gate rejection (client fingerprint): fast-failing without cross-key retry, key cooldown, or exit cooldown"
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", last_error)
                            }
                        );
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            Some(status_code),
                            last_kind.clone(),
                            last_error.clone(),
                            Some(err_body),
                            attempt_start.elapsed(),
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt + 1,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }
                    // Fall-through (non-zen 403 / no egress pool): keep the
                    // legacy key accounting unchanged (contract v1.4
                    // §10.2/§10.3 — only the M1 fingerprint-gate branch skips
                    // key cooling; A-M1-3/A-M1-4 semantics preserved).
                    self.pool.record_error(&key.id, pool_err);
                } else if status_code == 402 {
                    // 402 Payment Required is balance exhaustion by
                    // definition: never transparent-wait on it.
                    balance_exhausted = true;
                    last_kind = GatewayErrorKind::QuotaExhausted;
                    attempt_kinds.push(last_kind.clone());
                    self.pool
                        .record_error(&key.id, PoolErrorType::QuotaExhausted { retry_after });
                    // 402 is balance exhaustion = quota boundary: cool the
                    // exit that carried this attempt (contract egress
                    // semantics — each exit keeps an independent ledger).
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        let body_reset = parse_reset_duration(&err_body);
                        eg_pool.record_quota_exhausted(&eg_entry.id, body_reset.or(retry_after));
                    }
                } else if status.is_server_error() {
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    attempt_kinds.push(last_kind.clone());
                    self.pool.record_error(&key.id, PoolErrorType::ServerError);
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        eg_pool.record_transient_failure(&eg_entry.id);
                    }
                    if let Some(delay) =
                        transient_retry_delay(&self.pool, &key.id, attempt, max_attempts, None)
                    {
                        attempted_keys.retain(|id| id != &key.id);
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            Some(status_code),
                            last_kind.clone(),
                            last_error.clone(),
                            Some(err_body),
                            attempt_start.elapsed(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                } else if policy_decision == RetryCodeDecision::ForceRetry {
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    attempt_kinds.push(last_kind.clone());
                    self.pool.record_error(&key.id, PoolErrorType::ServerError);
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        eg_pool.record_transient_failure(&eg_entry.id);
                    }
                    if let Some(delay) = transient_retry_delay(&self.pool, &key.id, attempt, max_attempts, None) {
                        attempted_keys.retain(|id| id != &key.id);
                        self.emit_both(&key.id, attempt_idx, Some(status_code), last_kind.clone(), last_error.clone(), Some(err_body), attempt_start.elapsed());
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                } else {
                    // Client error that is not retryable (e.g. 400 Bad Request)
                    if is_transient_geo_gate(status_code, &err_body) {
                        if let Some(delay) = geo_gate_retry_delay(attempt, &self.pool) {
                            attempted_keys.retain(|id| id != &key.id);
                            self.emit_both(
                                &key.id,
                                attempt_idx,
                                Some(status_code),
                                GatewayErrorKind::ClientBadRequest,
                                last_error.clone(),
                                Some(err_body),
                                attempt_start.elapsed(),
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    self.emit_both(
                        &key.id,
                        attempt_idx,
                        Some(status_code),
                        GatewayErrorKind::ClientBadRequest,
                        last_error.clone(),
                        Some(err_body.clone()),
                        attempt_start.elapsed(),
                    );
                    return Err(CoreError::UpstreamStatusError {
                        status,
                        body: err_body,
                    });
                }
                self.emit_both(
                    &key.id,
                    attempt_idx,
                    Some(status_code),
                    last_kind.clone(),
                    last_error.clone(),
                    Some(err_body),
                    attempt_start.elapsed(),
                );
            }
        }

        let aggregated_error = format!(
            "{}{}",
            summarize_attempt_failures(&attempt_kinds),
            if last_error.is_empty() {
                String::new()
            } else {
                format!(": {}", last_error)
            }
        );
        Err(CoreError::AllRetriesFailed {
            retries: max_attempts,
            attempted_keys,
            last_error: aggregated_error,
            kind: last_kind,
        })
    }

    /// Execute a streaming request with failover before the first SSE chunk is yielded.
    /// Returns the response and the exact Instant when the winning attempt started.
    pub async fn execute_stream_request_with_timing(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<(reqwest::Response, Instant)> {
        let (resp, instant, _key_id) = self
            .execute_stream_request_with_timing_and_key(url, body)
            .await?;
        Ok((resp, instant))
    }

    /// Execute a streaming request with failover before the first SSE chunk is yielded.
    /// Returns (response, attempt_start_instant, winning_key_id).
    pub async fn execute_stream_request_with_timing_and_key(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<(reqwest::Response, Instant, String)> {
        let mut last_error = String::new();
        let mut last_kind = GatewayErrorKind::Internal;
        // R2: pre-seed with the outer retry loop's already-tried keys so a
        // Priority pool cannot re-select the same key across retries.
        let mut attempted_keys = self.excluded_keys.clone();
        let mut attempt_kinds = Vec::new();
        // Antigravity keys already force-refreshed once this request (P0-3
        // stale-token recovery): a second 401 on the same key is genuine.
        let mut refreshed_keys: Vec<String> = Vec::new();
        // 402 / balance-wording upstream body: waiting for a window cannot
        // fix an empty balance, so full-pool exhaustion must fail fast.
        let mut balance_exhausted = false;
        // Transparent-wait guard: at most one bounded hold on full pool
        // window exhaustion, so the rescue retry cannot spin forever.
        let mut pool_wait_done = false;
        // Circuit breaker: track consecutive network connection/transport failures
        // across distinct keys. If the physical wire/proxy is down, failing over
        // endlessly across all keys in the pool is futile and poisons healthy keys.
        let mut consecutive_network_failures = 0;

        let max_attempts = self.retry_policy.effective_max_attempts(self.max_retries, self.pool.total_key_count());

        for attempt in 0..max_attempts {
            if !(attempt == 0 && self.preserve_first_attempt_ttfb) {
                if let Some(rem) = self.remaining_pre_commit_budget() {
                if rem.is_zero() {
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    last_error = if last_error.is_empty() {
                        "Pre-commit wall-clock deadline exhausted before upstream attempt"
                            .to_string()
                    } else {
                        format!("Pre-commit wall-clock deadline exhausted: {}", last_error)
                    };
                    return Err(CoreError::AllRetriesFailed {
                        retries: attempt,
                        attempted_keys,
                        last_error,
                        kind: last_kind,
                    });
                }
                }
            }
            let attempt_start = Instant::now();
            let attempt_idx = attempt as u32;
            let select_start = Instant::now();
            let affinity_seed = body
                .get("messages")
                .and_then(|m| m.as_array())
                .and_then(|arr| arr.first())
                .and_then(|first| first.get("content").and_then(|c| c.as_str()))
                .and_then(crate::pool::hot_cache::PrefixFingerprint::compute)
                .map(|fp| fp.as_u64());
            // Family hint for 429 semantics only: selection no longer rejects
            // by probed family-exhaustion; the family ledger only records live
            // upstream 429 outcomes for later 429 classification.
            let quota_family = body
                .get("model")
                .and_then(|m| m.as_str())
                .and_then(crate::pool::entry::classify_quota_family);
            let pinned_candidate = if let Some(ref pk) = self.pinned_key {
                if !attempted_keys.iter().any(|ex| ex == pk) {
                    self.pool.snapshot_keys().into_iter().find(|k| {
                        k.id == *pk
                            && k.current_state() == crate::pool::entry::KeyState::Active
                            && KeyPool::budget_ok(k, self.rate_limits.as_ref())
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let key = match pinned_candidate {
                Some(pk) => pk,
                None => match self.pool.select_key_with_affinity_for_family(
                    affinity_seed,
                    &attempted_keys,
                    self.rate_limits.as_ref(),
                    quota_family,
                ) {
                    Ok(k) => k,
                    Err(e) => {
                        // Full-pool exhaustion: when window-shaped (per-minute/quota,
                        // not balance/auth-disabled), transparently wait up to
                        // DEFAULT_POOL_WAIT_MAX then retry the pool once.
                        if self
                            .maybe_window_wait(
                                &mut pool_wait_done,
                                &mut attempted_keys,
                                balance_exhausted,
                            )
                            .await
                        {
                            continue;
                        }
                        // Honest failure kind after the rescue wait (review
                        // 2026-10-04): family/quota boundaries surface as
                        // QuotaExhausted; short-window budget exhaustion as
                        // RateLimitExceeded with the real refill hint — never the
                        // misleading generic Internal that downstream reads as
                        // "gateway did attempt upstream" (it did not, for these).
                        if attempt > 0 {
                            // Honest kind for pure transport or lock contention exhaustion: when every
                            // attempt died on the wire (UpstreamUnavailable) or hit cross-replica
                            // serialization lock contention (LockContention),
                            // a quota cooldown belonging to an UNTRIED key — or a
                            // family-exhaustion verdict left by another request —
                            // is not evidence that THIS request exhausted quota.
                            // Rewriting to QuotaExhausted projected upstream
                            // unreachability/lock contention as 429 quota_exhausted and tripped
                            // dsh's isQuotaExceededError.
                            // `AuthInvalid` joins that set for the same reason: a
                            // 403 account-death (ToS disable / validation) says the
                            // ACCOUNT is unusable, never that its quota ran out
                            // (ADR 2026-11-12-antigravity-tos-403-unmatched-collapses-to-quota-exhausted).
                            let no_quota_evidence = !attempt_kinds.is_empty()
                                && attempt_kinds.iter().all(|k| {
                                    matches!(
                                        k,
                                        GatewayErrorKind::UpstreamUnavailable
                                            | GatewayErrorKind::LockContention
                                            | GatewayErrorKind::AuthInvalid
                                    )
                                });
                            if !no_quota_evidence {
                                if self.pool.any_key_quota_cooldown()
                                    || self.pool.any_key_family_exhausted_any()
                                {
                                    last_kind = GatewayErrorKind::QuotaExhausted;
                                } else if self
                                    .pool
                                    .exhausted_by_window_with_limits(self.rate_limits.as_ref())
                                {
                                    last_kind = GatewayErrorKind::RateLimitExceeded {
                                        retry_after: self.pool.window_refill_in_with_limits(
                                            self.rate_limits.as_ref(),
                                        ),
                                    };
                                }
                            }
                        }
                        // First-attempt pool exhaustion surfaces structurally so
                        // callers never string-match on the aggregated message.
                        if attempt == 0 {
                            self.emit_both(
                                "",
                                attempt_idx,
                                None,
                                e.kind(),
                                e.to_string(),
                                None,
                                attempt_start.elapsed(),
                            );
                            return Err(e);
                        }
                        self.emit_both(
                            "",
                            attempt_idx,
                            None,
                            last_kind.clone(),
                            last_error.clone(),
                            None,
                            attempt_start.elapsed(),
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", last_error)
                            }
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }
                },
            };

            attempted_keys.push(key.id.clone());
            self.emit_key_selected(&key.id, select_start.elapsed());

            // Short-window metering: admit this attempt now — the request is
            // counted into the window immediately and the key's
            // in-flight/concurrency slot is taken; the drop-guard releases
            // the slot exactly once at the end of this iteration. The stream
            // path has no usage here, so `tokens` stays 0 (known limitation).
            let _attempt_meter = AttemptMeterGuard::admit(key.meter());

            let effective_body =
                self.inject_zen_free_tier_tools(url, Self::prepare_effective_body(&key, body));
            let headers = match self
                .build_headers(&key, Some(effective_body.as_ref()))
                .await
            {
                Ok(h) => h,
                Err(e) => {
                    // Antigravity token-resolution failures carry their own
                    // kind: dead credentials isolate, transient refresh
                    // faults only cool (P0-3).
                    // RefreshSkipped means cross-replica lock is currently held by another replica:
                    // do NOT cool this key as the key credential is healthy and being updated.
                    if !matches!(&e, CoreError::RefreshSkipped { .. }) {
                        let pool_err = match &e {
                            CoreError::AuthInvalid { reason, .. } => PoolErrorType::AuthInvalid {
                                reason: Some(reason.clone()),
                            },
                            _ if key.is_antigravity() => PoolErrorType::NetworkError,
                            _ => PoolErrorType::AuthInvalid { reason: None },
                        };
                        self.pool.record_error(&key.id, pool_err);
                    }
                    last_error = e.to_string();
                    last_kind = e.kind();
                    attempt_kinds.push(last_kind.clone());
                    self.emit_both(
                        &key.id,
                        attempt_idx,
                        None,
                        last_kind.clone(),
                        last_error.clone(),
                        None,
                        attempt_start.elapsed(),
                    );
                    continue;
                }
            };

            let mut egress_entry: Option<Arc<EgressEntry>> = None;
            let (selected_client, allow_h1_fallback) = match &self.egress_pool {
                None => (&self.client, true),
                Some(eg_pool) => match eg_pool.select_egress() {
                    Ok(entry) => {
                        let proxy_client = entry
                            .url
                            .as_deref()
                            .and_then(|u| self.egress_clients.as_ref().and_then(|cs| cs.get(u)));
                        let is_direct = proxy_client.is_none();
                        let client = proxy_client.unwrap_or(&self.client);
                        egress_entry = Some(entry);
                        (client, is_direct)
                    }
                    Err(e) => {
                        let reselect = if self.egress_recovery_probe(url).await.is_some() {
                            eg_pool.select_egress()
                        } else {
                            Err(e)
                        };
                        match reselect {
                            Ok(entry) => {
                                let proxy_client = entry
                                    .url
                                    .as_deref()
                                    .and_then(|u| {
                                        self.egress_clients
                                            .as_ref()
                                            .and_then(|cs| cs.get(u))
                                    });
                                let is_direct = proxy_client.is_none();
                                let client = proxy_client.unwrap_or(&self.client);
                                egress_entry = Some(entry);
                                (client, is_direct)
                            }
                            Err(e) => {
                                last_error = format!("No available egress for {}: {}", key.id, e);
                                last_kind = GatewayErrorKind::QuotaExhausted;
                                attempt_kinds.push(last_kind.clone());
                                self.emit_both(
                                    &key.id,
                                    attempt_idx,
                                    None,
                                    last_kind.clone(),
                                    last_error.clone(),
                                    None,
                                    attempt_start.elapsed(),
                                );
                                return Err(CoreError::AllRetriesFailed {
                                    retries: attempt,
                                    attempted_keys,
                                    last_error,
                                    kind: last_kind,
                                });
                            }
                        }
                    }
                },
            };

            let serialized_body = match serde_json::to_vec(effective_body.as_ref()) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return Err(CoreError::AllRetriesFailed {
                        retries: attempt,
                        attempted_keys,
                        last_error: format!("failed to serialize upstream request body: {e}"),
                        kind: GatewayErrorKind::UpstreamUnavailable,
                    });
                }
            };
            let resp = match self
                .send_with_transport_resilience(
                    selected_client,
                    allow_h1_fallback,
                    url,
                    &headers,
                    &serialized_body,
                    attempt,
                )
                .await {
                Ok(r) => r,
                Err(err_str) => {
                    if err_str.contains("pre-commit wall-clock deadline exhausted") {
                        last_error = err_str;
                        last_kind = GatewayErrorKind::UpstreamUnavailable;
                        attempt_kinds.push(last_kind.clone());
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt,
                            attempted_keys,
                            last_error,
                            kind: last_kind,
                        });
                    }
                    let is_ttfb_timeout = err_str.contains("upstream TTFB timeout");
                    let is_upload_stall = err_str.contains("request body stalled");
                    let is_transport_connect_err = is_network_transport_connect_error(&err_str);
                    last_error = format!("Network error with {}: {}", key.id, err_str);
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    attempt_kinds.push(last_kind.clone());

                    // Key state protection: pure transport/connect errors, TTFB timeouts,
                    // and HTTP/2 upload flow-control stalls record a transient failure without
                    // poisoning cooldown status. Only true wire/connect errors advance the
                    // network circuit breaker.
                    if is_transport_connect_err {
                        self.pool.record_transient_failure(&key.id);
                        consecutive_network_failures += 1;
                    } else if is_ttfb_timeout || is_upload_stall {
                        self.pool.record_transient_failure(&key.id);
                        consecutive_network_failures = 0;
                    } else {
                        self.pool.record_error(&key.id, PoolErrorType::NetworkError);
                        consecutive_network_failures = 0;
                    }

                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        eg_pool.record_transient_failure(&eg_entry.id);
                    }

                    // Network Circuit Breaker: if 3 consecutive attempts across distinct keys
                    // fail with wire/connection failures, abort failover storm immediately.
                    if consecutive_network_failures >= 3 && self.pool.total_key_count() > 1 {
                        tracing::warn!(
                            consecutive = consecutive_network_failures,
                            key_id = %key.id,
                            "Network connection circuit breaker tripped: aborting futile key failover"
                        );
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            None,
                            last_kind.clone(),
                            last_error.clone(),
                            None,
                            attempt_start.elapsed(),
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", last_error)
                            }
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt + 1,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }

                    if let Some(delay) =
                        transient_retry_delay(&self.pool, &key.id, attempt, max_attempts, None)
                    {
                        attempted_keys.retain(|id| id != &key.id);
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            None,
                            last_kind.clone(),
                            last_error.clone(),
                            None,
                            attempt_start.elapsed(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    self.emit_both(
                        &key.id,
                        attempt_idx,
                        None,
                        last_kind.clone(),
                        last_error.clone(),
                        None,
                        attempt_start.elapsed(),
                    );
                    continue;
                }
            };
            {
                let status = resp.status();
                if status.is_success() {
                    self.pool.record_success(&key.id);
                    self.emit_headers(&key.id, attempt_idx, attempt_start.elapsed());
                    return Ok((resp, attempt_start, key.id.clone()));
                }

                let status_code = status.as_u16();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);

                // Error bodies are diagnostic only; cap before converting to
                // String so a hostile upstream cannot amplify memory/logs.
                const MAX_UPSTREAM_ERROR_BYTES: usize = 64 * 1024;
                let err_bytes = resp.bytes().await.unwrap_or_default();
                let err_body = String::from_utf8_lossy(
                    &err_bytes[..err_bytes.len().min(MAX_UPSTREAM_ERROR_BYTES)],
                )
                .to_string();
                last_error = format!("HTTP {} from {}: {}", status_code, key.id, err_body);

                let policy_decision = self.retry_policy.evaluate(status_code);
                if policy_decision == RetryCodeDecision::ForcePass {
                    self.emit_both(&key.id, attempt_idx, Some(status_code), GatewayErrorKind::ClientBadRequest, last_error.clone(), Some(err_body.clone()), attempt_start.elapsed());
                    return Err(CoreError::UpstreamStatusError { status, body: err_body });
                }
                if status_code == 429 {
                    // Balance-wording 429 (billing, not window): sets the
                    // fail-fast flag; the classification below is kept.
                    let balance_wording = is_balance_exhausted_body(&err_body);
                    if balance_wording {
                        balance_exhausted = true;
                    }
                    let (kind, pool_err) = classify_too_many_requests(&err_body, retry_after);
                    // Balance-wording 429 means the account balance is
                    // gone, not a sliding window closing: classify as
                    // quota so the boundary guard stops cross-provider
                    // failover instead of draining a second provider
                    // (bugfix 2026-10-02; mirrors the 403 balance path).
                    let (kind, pool_err) = if balance_wording {
                        (
                            GatewayErrorKind::QuotaExhausted,
                            PoolErrorType::QuotaExhausted { retry_after },
                        )
                    } else {
                        (kind, pool_err)
                    };
                    last_kind = kind;
                    attempt_kinds.push(last_kind.clone());
                    let transient_retry_after = match &pool_err {
                        PoolErrorType::RateLimit { retry_after } => *retry_after,
                        _ => None,
                    };
                    let is_quota = matches!(&pool_err, PoolErrorType::QuotaExhausted { .. });
                    let quota_reset = match &pool_err {
                        PoolErrorType::QuotaExhausted { retry_after } => *retry_after,
                        _ => None,
                    };
                    self.pool.record_error(&key.id, pool_err);
                    // Egress-level quota cooldown (contract
                    // 2026-10-07-egress-pool-contract): a quota-exhaustion
                    // 429 cools ONLY the offending exit for the advertised
                    // reset — body `Resets in` > `Retry-After` header >
                    // 900s default (record_quota_exhausted's internal
                    // fallback). Transient failures never cool an exit.
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        if is_quota {
                            let body_reset = parse_reset_duration(&err_body);
                            eg_pool
                                .record_quota_exhausted(&eg_entry.id, body_reset.or(retry_after));
                        }
                    }
                    // Family-scoped 429 writeback: an upstream quota reset
                    // records the family group's exhaustion immediately and
                    // is the ONLY source of family-ledger verdicts. The
                    // ledger is used for later 429 semantics + honest
                    // unlock hints, never for selection-time pre-rejection
                    // (ADR 2026-10-04-antigravity-group-quota-aware-scheduling).
                    if key.is_antigravity() {
                        if let (Some(fam), Some(reset)) = (quota_family, quota_reset) {
                            let reset_at = chrono::Utc::now()
                                + chrono::Duration::from_std(reset)
                                    .unwrap_or(chrono::Duration::hours(6));
                            key.set_family_quota_exhausted(fam, reset_at);
                        }
                    }
                    // zen 免费额度按出口 IP 记账：无出口池或仅单出口时其余 key
                    // 共享同一 IP 桶，继续跨 key 轮询只会放大 429/403（契约 C7，
                    // 2026-10-09；M2 扩展 2026-10-20 覆盖 pool len()<=1）。
                    if is_quota
                        && is_zen_free_usage_limit_body(&err_body)
                        && (self.egress_pool.is_none()
                            || self
                                .egress_pool
                                .as_ref()
                                .map(|p| p.len() <= 1)
                                .unwrap_or(true))
                    {
                        tracing::warn!(
                            key_id = %key.id,
                            provider = %self.observer_provider.as_deref().unwrap_or("unknown"),
                            egress_pool = false,
                            "zen free usage window exhausted on single egress: fast-failing without cross-key retry"
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() { String::new() } else { format!(": {}", last_error) }
                        );
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            Some(status_code),
                            last_kind.clone(),
                            last_error.clone(),
                            Some(err_body),
                            attempt_start.elapsed(),
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt + 1,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }
                    // Quota exhaustion closes the window: never retry the
                    // same key in-request, let the pool fail over / fail fast.
                    if !is_quota {
                        if let Some(delay) = transient_retry_delay(
                            &self.pool,
                            &key.id,
                            attempt,
                            max_attempts,
                            transient_retry_after,
                        ) {
                            attempted_keys.retain(|id| id != &key.id);
                            self.emit_both(
                                &key.id,
                                attempt_idx,
                                Some(status_code),
                                last_kind.clone(),
                                last_error.clone(),
                                Some(err_body),
                                attempt_start.elapsed(),
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    // Pool-level failover backoff: multi-key pools pause
                    // briefly before switching keys so a per-minute window
                    // shared across the account's keys is not swept in
                    // milliseconds (eliminates the observed 17-30× 429
                    // amplification on sense/deepseek-v4-flash).
                    if attempt + 1 < max_attempts {
                        if let Some(delay) = pool_failover_backoff(&self.pool) {
                            tokio::time::sleep(delay).await;
                        }
                    }
                } else if status_code == 401 {
                    match self
                        .recover_stale_antigravity_token(&key, &mut refreshed_keys)
                        .await
                    {
                        StaleTokenRecovery::RetrySameKey => {
                            attempted_keys.retain(|id| id != &key.id);
                            last_kind = GatewayErrorKind::AuthInvalid;
                            attempt_kinds.push(last_kind.clone());
                            self.emit_both(
                                &key.id,
                                attempt_idx,
                                Some(status_code),
                                last_kind.clone(),
                                last_error.clone(),
                                Some(err_body),
                                attempt_start.elapsed(),
                            );
                            continue;
                        }
                        StaleTokenRecovery::Recorded(kind) => {
                            last_kind = kind;
                            attempt_kinds.push(last_kind.clone());
                        }
                        StaleTokenRecovery::Passthrough => {
                            last_kind = GatewayErrorKind::AuthInvalid;
                            attempt_kinds.push(last_kind.clone());
                            self.pool
                                .record_error(&key.id, PoolErrorType::AuthInvalid { reason: None });
                        }
                    }
                } else if status_code == 403 {
                    // Balance-wording 403 (billing, not window): fail-fast
                    // flag only; the classification below is kept.
                    if is_balance_exhausted_body(&err_body) {
                        balance_exhausted = true;
                    }
                    let (kind, pool_err) = classify_forbidden(&err_body, retry_after);
                    last_kind = kind;
                    attempt_kinds.push(last_kind.clone());
                    // M1 (contract 2026-10-20-zen-403-hardening, v1.4 2026-10-21): an
                    // OpenCode zen free-tier gate 403 (`FreeTierError`) is a
                    // CLIENT-FINGERPRINT-level rejection (TLS/HTTP client
                    // fingerprint), not an exit-IP or key failure — same
                    // egress, same instant: official CLI (Bun) 200 vs rustls
                    // probe 403 even with a byte-identical ClientHello. With
                    // an egress pool, fast-fail immediately WITHOUT cooling
                    // the exit or the key (cooling would lock every exit/key
                    // 900s and keep the gateway dead after the upstream window
                    // recovers). Other 403s keep the legacy path untouched.
                    if matches!(last_kind, GatewayErrorKind::QuotaExhausted)
                        && is_zen_free_tier_gate_body(&err_body)
                        && self.egress_pool.is_some()
                    {
                        tracing::warn!(
                            key_id = %key.id,
                            provider = %self.observer_provider.as_deref().unwrap_or("unknown"),
                            egress_pool = true,
                            "zen free-tier gate rejection (client fingerprint): fast-failing without cross-key retry, key cooldown, or exit cooldown"
                        );
                        let aggregated_error = format!(
                            "{}{}",
                            summarize_attempt_failures(&attempt_kinds),
                            if last_error.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", last_error)
                            }
                        );
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            Some(status_code),
                            last_kind.clone(),
                            last_error.clone(),
                            Some(err_body),
                            attempt_start.elapsed(),
                        );
                        return Err(CoreError::AllRetriesFailed {
                            retries: attempt + 1,
                            attempted_keys,
                            last_error: aggregated_error,
                            kind: last_kind,
                        });
                    }
                    // Fall-through (non-zen 403 / no egress pool): keep the
                    // legacy key accounting unchanged (contract v1.4
                    // §10.2/§10.3 — only the M1 fingerprint-gate branch skips
                    // key cooling; A-M1-3/A-M1-4 semantics preserved).
                    self.pool.record_error(&key.id, pool_err);
                } else if status_code == 402 {
                    // 402 Payment Required is balance exhaustion by
                    // definition: never transparent-wait on it.
                    balance_exhausted = true;
                    last_kind = GatewayErrorKind::QuotaExhausted;
                    attempt_kinds.push(last_kind.clone());
                    self.pool
                        .record_error(&key.id, PoolErrorType::QuotaExhausted { retry_after });
                    // 402 is balance exhaustion = quota boundary: cool the
                    // exit that carried this attempt (contract egress
                    // semantics — each exit keeps an independent ledger).
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        let body_reset = parse_reset_duration(&err_body);
                        eg_pool.record_quota_exhausted(&eg_entry.id, body_reset.or(retry_after));
                    }
                } else if status.is_server_error() {
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    attempt_kinds.push(last_kind.clone());
                    self.pool.record_error(&key.id, PoolErrorType::ServerError);
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        eg_pool.record_transient_failure(&eg_entry.id);
                    }
                    if let Some(delay) =
                        transient_retry_delay(&self.pool, &key.id, attempt, max_attempts, None)
                    {
                        attempted_keys.retain(|id| id != &key.id);
                        self.emit_both(
                            &key.id,
                            attempt_idx,
                            Some(status_code),
                            last_kind.clone(),
                            last_error.clone(),
                            Some(err_body),
                            attempt_start.elapsed(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                } else if policy_decision == RetryCodeDecision::ForceRetry {
                    last_kind = GatewayErrorKind::UpstreamUnavailable;
                    attempt_kinds.push(last_kind.clone());
                    self.pool.record_error(&key.id, PoolErrorType::ServerError);
                    if let (Some(eg_pool), Some(eg_entry)) = (&self.egress_pool, &egress_entry) {
                        eg_pool.record_transient_failure(&eg_entry.id);
                    }
                    if let Some(delay) = transient_retry_delay(&self.pool, &key.id, attempt, max_attempts, None) {
                        attempted_keys.retain(|id| id != &key.id);
                        self.emit_both(&key.id, attempt_idx, Some(status_code), last_kind.clone(), last_error.clone(), Some(err_body), attempt_start.elapsed());
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                } else {
                    // Genuine 400s stay terminal; transient geo-gates earn
                    // one bounded same-key retry (see json path).
                    if is_transient_geo_gate(status_code, &err_body) {
                        if let Some(delay) = geo_gate_retry_delay(attempt, &self.pool) {
                            attempted_keys.retain(|id| id != &key.id);
                            self.emit_both(
                                &key.id,
                                attempt_idx,
                                Some(status_code),
                                GatewayErrorKind::ClientBadRequest,
                                last_error.clone(),
                                Some(err_body),
                                attempt_start.elapsed(),
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    self.emit_both(
                        &key.id,
                        attempt_idx,
                        Some(status_code),
                        GatewayErrorKind::ClientBadRequest,
                        last_error.clone(),
                        Some(err_body.clone()),
                        attempt_start.elapsed(),
                    );
                    return Err(CoreError::UpstreamStatusError {
                        status,
                        body: err_body,
                    });
                }
                self.emit_both(
                    &key.id,
                    attempt_idx,
                    Some(status_code),
                    last_kind.clone(),
                    last_error.clone(),
                    Some(err_body),
                    attempt_start.elapsed(),
                );
            }
        }

        let aggregated_error = format!(
            "{}{}",
            summarize_attempt_failures(&attempt_kinds),
            if last_error.is_empty() {
                String::new()
            } else {
                format!(": {}", last_error)
            }
        );
        Err(CoreError::AllRetriesFailed {
            retries: max_attempts,
            attempted_keys,
            last_error: aggregated_error,
            kind: last_kind,
        })
    }

    /// Execute a streaming request with failover before the first SSE chunk is yielded
    pub async fn execute_stream_request(
        &self,
        url: &str,
        body: &Value,
    ) -> Result<reqwest::Response> {
        self.execute_stream_request_with_timing(url, body)
            .await
            .map(|(resp, _)| resp)
    }
}

