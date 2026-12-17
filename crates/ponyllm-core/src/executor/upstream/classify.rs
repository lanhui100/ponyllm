#![allow(unused_imports)]
use crate::error::{CoreError, GatewayErrorKind, Result};
use crate::pool::{ApiKeyEntry, EgressEntry, EgressPool, KeyPool, KeyState, PoolErrorType};
use crate::telemetry::{GatewayEvent, StageTimings};
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};


/// Whether a network error message reflects an underlying connection/transport/DNS
/// failure (e.g. proxy unreachable, connection reset/refused, DNS resolution error,
/// or raw transport failure) rather than a response-phase error.
pub fn is_network_transport_connect_error(err_str: &str) -> bool {
    let lower = err_str.to_ascii_lowercase();
    lower.contains("error sending request")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("dns")
        || lower.contains("broken pipe")
        || lower.contains("proxy")
        || lower.contains("channel closed")
        || lower.contains("failed to lookup address")
}

pub fn is_transient_geo_gate(status_code: u16, err_body: &str) -> bool {
    if status_code != 400 {
        return false;
    }
    let lower = err_body.to_ascii_lowercase();
    lower.contains("failed_precondition")
        && (lower.contains("location is not supported")
            || lower.contains("unsupported_location")
            || lower.contains("unsupported location"))
}

/// Exact-match Google account-death signatures for 403 bodies (matched
/// against the lowercased body). Deliberately narrow: bare "violation" /
/// "suspended" substrings also match prompt safety rejections and other
/// recoverable 403s, and every permanent isolate burns a credential (P0-1).
pub(super) const TOS_ACCOUNT_DEATH_SIGNATURES: &[&str] = &[
    "terms_of_service_violation",
    "terms of service violation",
    "violated terms of service",
    // Observed antigravity body (2026-11-12, 7 accounts, `PERMISSION_DENIED`
    // "This service has been disabled in this account for violation of Terms
    // of Service. Please submit an appeal..."): the noun form "violation of
    // terms of service" is NOT covered by the past-tense variants above, so
    // the account fell through to the unknown-403 branch and was cooled only
    // 60s — it returned on the next minute to burn another attempt, and the
    // aggregate later surfaced as 429 `quota_exhausted` (ADR
    // `2026-11-12-antigravity-tos-403-unmatched-collapses-to-quota-exhausted`).
    "violation of terms of service",
    // Google's own sentence frame for a disabled account. Anchored on the
    // leading "service has been" on purpose: model-level / project-level
    // disablements ("the model has been disabled in this account", "the API
    // has not been enabled ...") describe a different blast radius and must
    // stay on the recoverable unknown-403 path instead of burning credentials.
    "service has been disabled in this account",
    "account_suspended",
    "account suspended",
    "consumer_suspended",
    "consumer suspended",
];

pub(super) fn is_tos_account_death(lower_body: &str) -> bool {
    TOS_ACCOUNT_DEATH_SIGNATURES
        .iter()
        .any(|sig| lower_body.contains(sig))
}

/// Google account-verification拦截签名（403 VALIDATION_REQUIRED）：账号本身
/// 需要人工验证（"Verify your account to continue"），与额度耗尽、ToS 封号
/// 都不是同一信号。公开给管理面探测路径复用，保证"请求失败"与"拨测失败"
/// 对同一 body 判定一致。
pub(super) const ACCOUNT_VALIDATION_SIGNATURES: &[&str] = &[
    "validation_required",
    "validationrequired",
    "verify your account",
];

pub fn is_account_validation_required(err_body: &str) -> bool {
    let lower = err_body.to_lowercase();
    ACCOUNT_VALIDATION_SIGNATURES
        .iter()
        .any(|sig| lower.contains(sig))
}

/// Google 账号/产品资格阻塞签名（403 "not eligible for"，reason=RESTRICTED_AGE）：
/// 账号当前被上游判定无某产品资格（观测例：Gemini Code Assist "must be 18 years
/// old or older"）。刻意收窄到**账号级实体锚点**——只有"your (current) account is
/// not eligible"或上游自己的 `restricted_age` 状态码才算数；模型/项目级或
/// prompt 级 "not eligible" 措辞（无账号实体）若误判会把整个账号冻 3 天，
/// 让其它可服务模型停摆。与 VALIDATION_REQUIRED（需人工验证）不同：资格问题
/// 没有"完成验证"动作，只能等上游状态变化，故走长冷冻而非永久隔离。
pub(super) const ACCOUNT_ELIGIBILITY_SIGNATURES: &[&str] = &[
    "your current account is not eligible for",
    "your account is not eligible for",
    "your current account is not eligible",
    "restricted_age",
];

pub fn is_account_eligibility_revoked(err_body: &str) -> bool {
    let lower = err_body.to_lowercase();
    ACCOUNT_ELIGIBILITY_SIGNATURES
        .iter()
        .any(|sig| lower.contains(sig))
}

/// Classify a 403 body into (gateway kind, pool action).
///
/// - Exact ToS death signature → permanent `PolicyViolation` isolate
///   (still guarded by the pool mass-disable breaker).
/// - Account/product-eligibility signature (`"not eligible for"` /
///   `RESTRICTED_AGE`, account-anchored) → long `AccountEligibility` freeze:
///   the account is frozen for days and the pool routes around it (see
///   2026-10-04 upstream-eligibility-403-freeze ADR). Checked BEFORE the
///   validation branch: Antigravity sometimes returns the same "not eligible"
///   condition with `"status":"VALIDATION_REQUIRED"` (observed externally),
///   and freezing is self-healing while permanent isolation is not.
/// - Account-validation signature (`VALIDATION_REQUIRED`) → permanent
///   `AccountValidationRequired` isolate: needs human verification, never
///   auto-recovers by waiting for a quota window.
/// - Quota wording → `QuotaExhausted` kind for honest downstream errors,
///   but only a cooldown on the pool: real quota recovers at resetTime
///   and throttling clears on its own (P0-2).
/// - Unknown 403 → 60s cooling + warning. A new Google wording, locale
///   variant, or WAF flap must never burn a credential on first sight.
pub fn classify_forbidden(
    err_body: &str,
    retry_after: Option<Duration>,
) -> (GatewayErrorKind, PoolErrorType) {
    let lower = err_body.to_lowercase();
    if is_tos_account_death(&lower) {
        (
            GatewayErrorKind::AuthInvalid,
            PoolErrorType::PolicyViolation,
        )
    } else if is_account_eligibility_revoked(err_body) {
        // Account/product-eligibility 403 (observed: Gemini Code Assist
        // "Your current account is not eligible for ..." on Antigravity,
        // reason=RESTRICTED_AGE). Not a 60s blip (that hammered the account
        // every minute and exhausted whole pools mid-request) and not a
        // permanent isolate: freeze the account for days so scheduling routes
        // around it and the agent run keeps going on the next available key.
        (
            GatewayErrorKind::AuthInvalid,
            PoolErrorType::AccountEligibility {
                reason: Some(err_body.to_string()),
            },
        )
    } else if is_account_validation_required(err_body) {
        (
            GatewayErrorKind::AuthInvalid,
            PoolErrorType::AccountValidationRequired,
        )
    } else if is_zen_free_tier_gate_body(err_body) {
        // OpenCode zen free-tier gate (`FreeTierError`): only the official
        // client may use `*-free` models, so a proxy replay that trips this
        // gate is not a transient blip — cool as quota (honest
        // `quota_exhausted` signal, boundary guard stops failover).
        (
            GatewayErrorKind::QuotaExhausted,
            PoolErrorType::QuotaExhausted {
                retry_after: retry_after.or(Some(Duration::from_secs(900))),
            },
        )
    } else if body_has_rate_limit_signal(err_body) {
        // Transient rate-limit signal wins over quota wording, mirroring the
        // 429 path: Sense/商汤 mislabels RPM/TPM rejections as
        // `type: "quota_exceeded_error"` even on 403, and treating those as
        // account quota exhaustion would cool the key for ~15 minutes and
        // shut down pool failover for a window that recovers on its own.
        (
            GatewayErrorKind::RateLimitExceeded { retry_after },
            PoolErrorType::RateLimit { retry_after },
        )
    } else if is_balance_exhausted_body(err_body) {
        // Billing terminal (balance/credit/budget wording) is quota-shaped:
        // it never recovers by waiting for a sliding window.
        (
            GatewayErrorKind::QuotaExhausted,
            PoolErrorType::QuotaExhausted {
                retry_after: retry_after.or(Some(Duration::from_secs(900))),
            },
        )
    } else if lower.contains("quota")
        || lower.contains("#3501")
        || lower.contains("resource_exhausted")
        || lower.contains("quota_exceeded")
    {
        (
            GatewayErrorKind::QuotaExhausted,
            PoolErrorType::QuotaExhausted {
                retry_after: retry_after.or(Some(Duration::from_secs(900))),
            },
        )
    } else if lower.contains("#1008") || lower.contains("unsupported_location") {
        (
            GatewayErrorKind::RateLimitExceeded {
                retry_after: Some(Duration::from_secs(300)),
            },
            PoolErrorType::RateLimit {
                retry_after: Some(Duration::from_secs(300)),
            },
        )
    } else {
        tracing::warn!(
            body_preview = %err_body.chars().take(300).collect::<String>(),
            "unknown 403 body: cooling 60s instead of permanent isolate"
        );
        (
            GatewayErrorKind::UpstreamUnavailable,
            PoolErrorType::RateLimit {
                retry_after: Some(Duration::from_secs(60)),
            },
        )
    }
}

/// Classify a probe-obtained upstream failure into the SAME pool action the
/// request path would apply for *authoritative account signals*, so backend
/// probes (keepalive quota refresh, admin refresh/dial-test) freeze an
/// eligibility-rejected account just like a live request would.
///
/// Deliberately narrower than the request path:
/// - Only **deterministic hard signals** are acted on: `AccountEligibility`
///   (long freeze), `AccountValidationRequired` / `PolicyViolation` (isolate).
/// - Soft signals (quota/rate-limit cooldowns) and the unknown-403 60s
///   fallback return `None`: a probe targeting `fetchAvailableModels` must
///   never cool a healthy key over a WAF/HTML/scope 403 or a quota-shaped
///   blip — probes are observability, not the traffic path (the observed
///   2026-10-04 `quota_probe_failed` was exactly such a transport misread).
pub fn classify_probe_failure(status: u16, body: &str) -> Option<PoolErrorType> {
    if status != 403 {
        return None;
    }
    let (_, pool_err) = classify_forbidden(body, None);
    match &pool_err {
        PoolErrorType::AccountEligibility { .. }
        | PoolErrorType::AccountValidationRequired
        | PoolErrorType::PolicyViolation => Some(pool_err),
        _ => None,
    }
}

/// Parse the human-readable reset hint Google embeds in quota bodies,
/// e.g. `"Resets in 15h21m26s."`. Compact `<d>d<hh>h<mm>m<ss>s` groups are
/// accepted in any combination/order; a bare number without a unit is not a
/// match (it is some other "resets in 5 ..." sentence), and only the compact
/// ASCII form is recognised — word forms ("2 days") and full-width digits are
/// intentionally not parsed, so callers fall back to the conservative default
/// instead of guessing.
pub fn parse_reset_duration(body: &str) -> Option<Duration> {
    let lower = body.to_ascii_lowercase();
    let marker = "resets in";
    let start = lower.find(marker)? + marker.len();
    let tail = &lower[start..];
    let mut chars = tail.chars().peekable();
    let mut total_secs: u64 = 0;
    let mut matched = false;
    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let mut digits = String::new();
        while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
            digits.push(chars.next().expect("peeked digit"));
        }
        if digits.is_empty() {
            break;
        }
        let unit = match chars.peek().copied() {
            Some('d') => 86_400u64,
            Some('h') => 3_600,
            Some('m') => 60,
            Some('s') => 1,
            // Number not followed by a unit: not the Google reset shape.
            _ => break,
        };
        chars.next();
        // A garbled later group invalidates the whole hint: a partial value
        // (e.g. "1h999999999999999999999s") must not become a real cooldown.
        let value: u64 = digits.parse().ok()?;
        total_secs = total_secs.saturating_add(value.saturating_mul(unit));
        matched = true;
    }
    if matched && total_secs > 0 {
        Some(Duration::from_secs(total_secs))
    } else {
        None
    }
}

/// Whether a failure body carries a transient per-minute rate-limit signal:
/// `rate_limit` / `rate limit`, the `rpm`/`tpm`/`qps` tokens, per-minute or
/// per-second phrasing, or concurrency limits.
///
/// Shared by the 429 and 403 classifiers: these signals must never be read as
/// account quota exhaustion, even when the upstream provider errantly labels
/// the rejection `type: "quota_exceeded_error"` (observed on Sense/商汤 RPM
/// limits). `_` is kept inside a token so `rpm_user`/`corp_tpm` identifiers
/// stay intact, while `/` splits `tpm/rpm` into two rate-limit words.
pub fn body_has_rate_limit_signal(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("requests per minute")
        || lower.contains("tokens per minute")
        || lower.contains("queries per second")
        || lower.contains("concurrency")
        || lower
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| matches!(word, "rpm" | "tpm" | "qps"))
}

/// Whether a 429 body is account/model quota exhaustion rather than a
/// transient rate limit. Google's cloudcode-pa returns
/// `"status": "RESOURCE_EXHAUSTED"` / `reason: "QUOTA_EXHAUSTED"` with
/// `"Individual quota reached. ... Resets in 15h21m26s."`, and treating that
/// as a 3-second rate-limit blip is what keeps hammering a closed window.
///
/// Deliberately narrow: per-minute TPM/RPM bodies ("TPM quota exceeded") carry
/// neither the reason code nor a long reset window and must keep the short
/// rate-limit path. Only a quota body with an advertised reset of 5+ minutes
/// is treated as a windowed quota even without the explicit reason code.
///
/// Transient rate-limit signals are detected FIRST via
/// [`body_has_rate_limit_signal`], because upstreams such as Sense/商汤
/// mislabel an RPM rejection as `type: "quota_exceeded_error"` while the
/// `message` only says `"rpm exhausted"`.
pub fn is_quota_exhausted_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if body_has_rate_limit_signal(body) {
        return false;
    }

    lower.contains("quota_exhausted")
        || lower.contains("individual quota")
        || (lower.contains("quota")
            && parse_reset_duration(body)
                .map(|d| d >= Duration::from_secs(300))
                .unwrap_or(false))
}

/// OpenCode zen free-tier *usage-limit* body (`FreeUsageLimitError`, 429 from
/// the Console/proxy). Despite the `"Rate limit exceeded"` message, this is a
/// windowed *usage quota* (recovers at the Console window reset), not a
/// transient per-request rate limit. Classifying it as `RateLimit` was what
/// escalated every zen key into 5m→2h cooldowns and surfaced a misleading
/// gateway-side `rate_limit_exceeded` to clients while the upstream had only
/// closed its free window. Matched by the upstream's own type name so generic
/// `"rate limit"` wording on other upstreams is untouched.
pub fn is_zen_free_usage_limit_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("freeusagelimiterror") || lower.contains("free usage limit")
}

/// OpenCode zen free-tier *gate* rejection (`FreeTierError`, 403): the Console
/// only serves `*-free` models to requests that look like the official
/// OpenCode client. A proxied replay that trips this gate does not recover by
/// waiting for a window — cool it as quota so the pool surfaces an honest
/// `quota_exhausted` signal (and the quota boundary guard stops cross-provider
/// failover) instead of cycling generic unknown-403 60s rate-limit cooldowns.
pub fn is_zen_free_tier_gate_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("freetiererror") || lower.contains("free tier can only be used")
}

/// Whether a 429 body is the native Gemini Developer API quota rejection.
///
/// Gemini's 429 shape (observed on `generativelanguage.googleapis.com`):
/// `{"error": {"code": 429, "message": "You exceeded your current quota,
/// please check your plan and billing details.", "status": "RESOURCE_EXHAUSTED",
/// "details": [{"@type": "type.googleapis.com/google.rpc.RetryInfo",
/// "retryDelay": "12s"}]}}`. Without this branch the body fell through to the
/// transient `RateLimit` path, which cools a closed daily/monthly window for a
/// few seconds and hammers the upstream — the same anti-hammering argument as
/// the cloudcode (`QUOTA_EXHAUSTED` + `Resets in ...`) and zen free-window
/// branches.
///
/// Underscore/hyphen separators are normalized so the protobuf enum
/// (`RESOURCE_EXHAUSTED`) and prose spellings match the same tokens.
/// Transient rate-limit signals win (per [`body_has_rate_limit_signal`]): an
/// upstream that mislabels an RPM rejection `quota_exceeded_error` (Sense/商汤)
/// or a `"TPM quota exceeded"` body must keep the short rate-limit path.
pub fn is_gemini_quota_body(body: &str) -> bool {
    if body_has_rate_limit_signal(body) {
        return false;
    }
    let normalized = body
        .to_ascii_lowercase()
        .replace(|c: char| c == '_' || c == '-', " ");
    normalized.contains("resource exhausted")
        || normalized.contains("resource has been exhausted")
        || normalized.contains("exceeded your current quota")
}

/// Parse Gemini's `RetryInfo.retryDelay` hint (`"retryDelay": "12s"`,
/// protobuf-duration style; also accepts `retry_delay` / `retry-delay` keys,
/// `=` separators, and fractional seconds such as `"0.5s"`).
///
/// Returns `None` when no hint is present or the value is unparseable/zero, so
/// callers fall back to `Resets in ...` / `Retry-After` / the pool default.
/// Sub-millisecond precision is truncated; `ms` is accepted because some
/// gateways re-serialize the duration.
pub fn parse_gemini_retry_delay(body: &str) -> Option<Duration> {
    let lower = body.to_ascii_lowercase();
    let marker = ["retrydelay", "retry_delay", "retry-delay"]
        .iter()
        .filter_map(|m| lower.find(m))
        .min()?;
    let tail = &lower[marker..];
    let tail = &tail[tail.find([':', '='])? + 1..];
    let tail = tail.trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');

    let mut chars = tail.chars().peekable();
    let mut whole = String::new();
    while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
        whole.push(chars.next().expect("peeked digit"));
    }
    let mut frac = String::new();
    if chars.peek() == Some(&'.') {
        chars.next();
        while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
            frac.push(chars.next().expect("peeked fraction digit"));
        }
    }
    if whole.is_empty() {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    let unit: String = chars
        .by_ref()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    let unit_ms: u64 = match unit.as_str() {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        // Bare number without a unit: not a protobuf duration, refuse to guess.
        _ => return None,
    };
    // First three fraction digits = milliseconds of the stated unit.
    let mut frac_ms_text: String = frac.chars().take(3).collect();
    while frac_ms_text.len() < 3 {
        frac_ms_text.push('0');
    }
    let frac_ms: u64 = frac_ms_text.parse().unwrap_or(0);
    let total_ms = whole
        .checked_mul(unit_ms)?
        .checked_add(frac_ms.saturating_mul(unit_ms) / 1_000)?;
    if total_ms == 0 {
        None
    } else {
        Some(Duration::from_millis(total_ms))
    }
}

/// Classify a 429 into (gateway kind, pool action).
///
/// - OpenCode zen free usage-limit (`FreeUsageLimitError`) → `QuotaExhausted`
///   even though the message says "Rate limit exceeded": the free window is
///   closed, and the quota boundary guard must stop cross-provider failover.
/// - Native Gemini quota (`RESOURCE_EXHAUSTED` / "exceeded your current
///   quota") → `QuotaExhausted`; the cooling window prefers the body
///   `Resets in ...` hint, then the `Retry-After` header, then the Gemini
///   `RetryInfo.retryDelay` value.
/// - Quota wording → `QuotaExhausted` cooling for the advertised reset (body
///   `Resets in ...` first, then the `Retry-After` header, then the pool's
///   conservative default). No same-key transient retry: the window is closed.
/// - Anything else → `RateLimit`, preserving the legacy short
///   exponential/jittered cooldown and the singleton transient retry.
pub(super) fn classify_too_many_requests(
    err_body: &str,
    retry_after: Option<Duration>,
) -> (GatewayErrorKind, PoolErrorType) {
    if is_zen_free_usage_limit_body(err_body) {
        return (
            GatewayErrorKind::QuotaExhausted,
            PoolErrorType::QuotaExhausted { retry_after },
        );
    }
    if is_gemini_quota_body(err_body) {
        return (
            GatewayErrorKind::QuotaExhausted,
            PoolErrorType::QuotaExhausted {
                retry_after: parse_reset_duration(err_body)
                    .or(retry_after)
                    .or_else(|| parse_gemini_retry_delay(err_body)),
            },
        );
    }
    let body_reset = parse_reset_duration(err_body);
    if is_quota_exhausted_body(err_body) {
        (
            GatewayErrorKind::QuotaExhausted,
            PoolErrorType::QuotaExhausted {
                retry_after: body_reset.or(retry_after),
            },
        )
    } else {
        let retry_after = retry_after.or(body_reset);
        (
            GatewayErrorKind::RateLimitExceeded { retry_after },
            PoolErrorType::RateLimit { retry_after },
        )
    }
}

/// Whether a failure body (429/402/403) means the *account balance* is gone
/// rather than a time-window being closed. Balance exhaustion never recovers
/// by waiting for a sliding window, so the transparent pool-wait must be
/// suppressed: fail fast with the existing classification.
///
/// Deliberately broad token matching ("balance"/"credit"/"budget"/"payment
/// required") — these only run against upstream error bodies, where a hit is
/// far more likely a billing signal than an innocent identifier.
pub fn is_balance_exhausted_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("balance")
        || lower.contains("credit")
        || lower.contains("budget")
        || lower.contains("payment required")
}

/// Outcome of the stale-token recovery attempt for an Antigravity 401.
pub(super) enum StaleTokenRecovery {
    /// Forced refresh healed the token: caller must retry the same key.
    RetrySameKey,
    /// Recovery ran and already recorded the pool outcome: caller only
    /// sets `last_kind`, no further recording.
    Recorded(GatewayErrorKind),
    /// Not applicable (static key, or this key already refreshed once
    /// this request): caller runs the legacy path.
    Passthrough,
}
/// One bounded same-key retry for a transient geo-gate on a **singleton**
/// pool: the gate is egress/account-level, so failing over is pointless and
/// there is no other key anyway. Fires at most once per request (`attempt ==
/// 0`) with a ~2.5s backoff — enough for sub-10s blips, short enough that
/// multi-minute storms still surface fast. Never records pool state (the key
/// is healthy; cf. reference gateways that auto-ban credentials on these).
pub(super) fn geo_gate_retry_delay(attempt: usize, pool: &KeyPool) -> Option<Duration> {
    if attempt != 0 || pool.total_key_count() != 1 {
        return None;
    }
    Some(Duration::from_millis(2500))
}

