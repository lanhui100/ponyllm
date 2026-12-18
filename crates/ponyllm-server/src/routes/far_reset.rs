//! Far-reset 429 client-stop headers & protocol-specific envelopes (P0-2).
//!
//! When a 429 error represents quota exhaustion or a long reset window
//! (> [`FAR_RESET_THRESHOLD_SECS`], 5 minutes), SDKs such as Claude Code,
//! Codex, OpenAI, and Anthropic would otherwise sleep for hours waiting on
//! `Retry-After`. Injecting `X-Should-Retry: false` (and `usage_limit_reached`
//! + `resets_at` on `/v1/responses`) lets clients fail fast while preserving
//! the honest `Retry-After` header for upstream-aware callers.

use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use ponyllm_core::error::GatewayErrorKind;
use serde_json::json;

/// Longest `Retry-After` (seconds) still treated as a short rate limit.
/// Matches Gemini CLI `MAX_RETRYABLE_DELAY_SECONDS` (300s).
pub const FAR_RESET_THRESHOLD_SECS: u64 = 300;

/// Returns `true` when the failure should instruct SDKs not to auto-retry:
/// either genuine `QuotaExhausted`, or a `RateLimitExceeded` whose reset
/// (either on the error kind itself or in the computed `retry_after_secs`)
/// is further away than [`FAR_RESET_THRESHOLD_SECS`].
pub fn is_far_reset_429(kind: &GatewayErrorKind, retry_after_secs: Option<u64>) -> bool {
    match kind {
        GatewayErrorKind::QuotaExhausted => true,
        GatewayErrorKind::RateLimitExceeded { retry_after } => {
            retry_after.is_some_and(|d| d.as_secs() > FAR_RESET_THRESHOLD_SECS)
                || retry_after_secs.is_some_and(|s| s > FAR_RESET_THRESHOLD_SECS)
        }
        _ => false,
    }
}

/// Resolve the effective Retry-After seconds, preferring an explicit far-reset
/// duration on `RateLimitExceeded` over a shorter clamped value.
pub fn effective_retry_after_secs(
    kind: &GatewayErrorKind,
    retry_after_secs: Option<u64>,
) -> Option<u64> {
    if let GatewayErrorKind::RateLimitExceeded {
        retry_after: Some(d),
    } = kind
    {
        if d.as_secs() > FAR_RESET_THRESHOLD_SECS {
            return Some(d.as_secs().max(retry_after_secs.unwrap_or(0)));
        }
    }
    retry_after_secs
}

/// Attach `Retry-After` (if present) and, for far-reset / quota 429s,
/// `X-Should-Retry: false` so SDKs do not block for hours.
pub fn apply_retry_and_stop_headers(
    resp: &mut Response,
    kind: &GatewayErrorKind,
    retry_after_secs: Option<u64>,
) {
    let eff = effective_retry_after_secs(kind, retry_after_secs);
    if let Some(secs) = eff {
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
    }
    if is_far_reset_429(kind, eff) {
        resp.headers_mut()
            .insert("x-should-retry", HeaderValue::from_static("false"));
    }
}

/// Project a `/v1/responses` error response. For far-reset / quota 429s,
/// emits `type: "usage_limit_reached"` and `code: "insufficient_quota"`
/// (plus `resets_at` when known) so Codex and OpenCode stop immediately;
/// otherwise delegates to `project_openai_error`.
pub fn project_responses_error(
    kind: &GatewayErrorKind,
    message: &str,
    retry_after_secs: Option<u64>,
) -> Response {
    let eff = effective_retry_after_secs(kind, retry_after_secs);
    if is_far_reset_429(kind, eff) {
        let mut err_obj = json!({
            "message": message,
            "type": "usage_limit_reached",
            "code": "insufficient_quota",
        });
        if let Some(secs) = eff {
            if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                let resets_at = now.as_secs().saturating_add(secs);
                if let Some(map) = err_obj.as_object_mut() {
                    map.insert("resets_at".to_string(), json!(resets_at));
                }
            }
        }
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": err_obj }))).into_response();
    }
    crate::extractors::project_openai_error(kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::time::Duration;

    #[test]
    fn far_reset_classification_distinguishes_short_rl_and_quota() {
        assert!(is_far_reset_429(&GatewayErrorKind::QuotaExhausted, None));
        assert!(is_far_reset_429(&GatewayErrorKind::QuotaExhausted, Some(60)));
        assert!(!is_far_reset_429(
            &GatewayErrorKind::RateLimitExceeded { retry_after: None },
            Some(30)
        ));
        assert!(!is_far_reset_429(
            &GatewayErrorKind::RateLimitExceeded { retry_after: None },
            Some(300)
        ));
        assert!(is_far_reset_429(
            &GatewayErrorKind::RateLimitExceeded { retry_after: None },
            Some(301)
        ));
        // Even if caller passed clamped 60s, an inner far-reset Duration triggers stop.
        assert!(is_far_reset_429(
            &GatewayErrorKind::RateLimitExceeded {
                retry_after: Some(Duration::from_secs(3600))
            },
            Some(60)
        ));
        assert!(!is_far_reset_429(
            &GatewayErrorKind::UpstreamUnavailable,
            Some(3600)
        ));
    }

    #[tokio::test]
    async fn responses_far_reset_emits_usage_limit_reached_and_stop_header() {
        let mut resp = project_responses_error(
            &GatewayErrorKind::QuotaExhausted,
            "weekly quota exhausted",
            Some(3600),
        );
        apply_retry_and_stop_headers(&mut resp, &GatewayErrorKind::QuotaExhausted, Some(3600));

        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers().get("x-should-retry").and_then(|v| v.to_str().ok()),
            Some("false")
        );
        assert_eq!(
            resp.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            Some("3600")
        );

        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "usage_limit_reached");
        assert_eq!(body["error"]["code"], "insufficient_quota");
        assert!(body["error"]["resets_at"].as_u64().is_some());
    }

    #[tokio::test]
    async fn responses_far_reset_omits_resets_at_when_retry_after_unknown() {
        let resp = project_responses_error(&GatewayErrorKind::QuotaExhausted, "quota gone", None);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "usage_limit_reached");
        assert!(body["error"].get("resets_at").is_none());
    }

    #[tokio::test]
    async fn far_reset_rate_limit_preserves_unclamped_retry_after_and_sets_stop() {
        let kind = GatewayErrorKind::RateLimitExceeded {
            retry_after: Some(Duration::from_secs(7200)),
        };
        let ra = crate::extractors::retry_after_secs(&kind, None);
        assert_eq!(ra, Some(7200));

        let mut resp = project_responses_error(&kind, "window closed", ra);
        apply_retry_and_stop_headers(&mut resp, &kind, ra);
        assert_eq!(
            resp.headers().get("x-should-retry").and_then(|v| v.to_str().ok()),
            Some("false")
        );
        assert_eq!(
            resp.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            Some("7200")
        );
    }

    #[tokio::test]
    async fn short_rate_limit_does_not_set_should_retry_false() {
        let kind = GatewayErrorKind::RateLimitExceeded { retry_after: None };
        let mut resp = project_responses_error(&kind, "rpm limit", Some(15));
        apply_retry_and_stop_headers(&mut resp, &kind, Some(15));

        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().get("x-should-retry").is_none());
        assert_eq!(
            resp.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            Some("15")
        );
    }
}
