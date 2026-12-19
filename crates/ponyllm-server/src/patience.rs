//! Full-pool transient overload SSE keepalive patience waiting (P1-3).
//!
//! When `patience_secs > 0` (opt-in; default `0` preserves legacy fast-fail)
//! and all candidate providers fail a streaming request with a **transient**
//! overload error (short-reset 429 rate-limit or 5xx `UpstreamUnavailable`),
//! the gateway immediately opens an HTTP 200 SSE stream, emits `: keepalive\n`
//! comments during bounded exponential backoff (`2s -> 4s -> 8s -> 16s -> 30s`),
//! and seamlessly pipes the live upstream SSE stream once a candidate recovers.
//!
//! Far-reset 429s (`> 300s`), quota exhaustion, auth errors, and client 4xx
//! errors are never eligible for patience waiting and always fail fast.

use crate::routes::far_reset::FAR_RESET_THRESHOLD_SECS;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use ponyllm_core::GatewayErrorKind;
use serde_json::json;
use std::future::Future;
use std::time::{Duration, Instant};

/// Upper bound on configured `patience_secs` (240s, strictly below DSH's 300s
/// stream idle watchdog and aligned with magpie's `PatienceLongest`).
pub const MAX_PATIENCE_SECS: u64 = 240;
/// Bounded exponential backoff schedule (seconds) between patience retry attempts.
pub const PATIENCE_BACKOFF_SECS: &[u64] = &[2, 4, 8, 16, 30];
/// SSE comment keepalive line (single newline, matching magpie's `sseWriter.comment`
/// to avoid strict SSE parsers treating a trailing blank line as an empty event).
pub const SSE_KEEPALIVE_BYTES: &[u8] = b": keepalive\n";

/// Downstream wire protocol for formatting a patience-exhausted SSE error frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatienceProtocol {
    OpenAiChat,
    AnthropicMessages,
    OpenAiResponses,
}

/// Outcome of one patience retry attempt.
pub enum PatienceAttempt<S> {
    /// Upstream recovered and returned a live downstream SSE byte stream.
    Recovered(S),
    /// Still transiently overloaded; may retry if patience budget remains.
    TransientOverload {
        retry_after_secs: Option<u64>,
        message: String,
    },
    /// Non-transient failure (e.g. quota exhausted, auth, 4xx): stop waiting immediately.
    Fatal(String),
}

/// Normalize configured `patience_secs` into an optional bounded budget.
pub fn effective_patience_budget(patience_secs: u64) -> Option<Duration> {
    if patience_secs == 0 {
        None
    } else {
        Some(Duration::from_secs(patience_secs.min(MAX_PATIENCE_SECS)))
    }
}

/// Returns `true` only when the error represents a short-lived transient overload
/// that is worth waiting out with SSE keepalives.
pub fn is_patience_eligible(kind: &GatewayErrorKind, retry_after_secs: Option<u64>) -> bool {
    match kind {
        GatewayErrorKind::RateLimitExceeded { retry_after } => {
            let inner_far = retry_after
                .map(|d| d.as_secs() > FAR_RESET_THRESHOLD_SECS)
                .unwrap_or(false);
            let outer_far = retry_after_secs
                .map(|s| s > FAR_RESET_THRESHOLD_SECS)
                .unwrap_or(false);
            !inner_far && !outer_far
        }
        GatewayErrorKind::UpstreamUnavailable => true,
        _ => false,
    }
}

/// Compute the next bounded backoff sleep duration given the retry index,
/// remaining patience budget, and optional `Retry-After` hint.
pub fn next_patience_delay(
    attempt: usize,
    remaining: Duration,
    retry_after_hint_secs: Option<u64>,
    schedule_secs: &[u64],
) -> Option<Duration> {
    if remaining.is_zero() || schedule_secs.is_empty() {
        return None;
    }
    let idx = attempt.min(schedule_secs.len() - 1);
    let base_secs = schedule_secs[idx];
    let max_step = *schedule_secs.last().unwrap_or(&30);
    let desired_secs = match retry_after_hint_secs {
        Some(h) if h > 0 => base_secs.max(h.min(max_step)),
        _ => base_secs,
    };
    let delay = Duration::from_secs(desired_secs).min(remaining);
    if delay.is_zero() {
        None
    } else {
        Some(delay)
    }
}

/// Build a protocol-valid SSE error termination payload when patience expires or hits a fatal error.
pub fn build_patience_error_sse(protocol: PatienceProtocol, message: &str) -> Bytes {
    match protocol {
        PatienceProtocol::OpenAiChat => {
            let payload = json!({
                "error": {
                    "message": message,
                    "type": "server_error",
                    "code": "patience_exhausted"
                }
            });
            Bytes::from(format!("data: {payload}\n\ndata: [DONE]\n\n"))
        }
        PatienceProtocol::AnthropicMessages => {
            let payload = json!({
                "type": "error",
                "error": {
                    "type": "overloaded_error",
                    "message": message
                }
            });
            Bytes::from(format!("event: error\ndata: {payload}\n\n"))
        }
        PatienceProtocol::OpenAiResponses => {
            let payload = json!({
                "type": "error",
                "code": "patience_exhausted",
                "message": message
            });
            Bytes::from(format!("event: error\ndata: {payload}\n\n"))
        }
    }
}

/// Spawn an SSE keepalive patience stream using the production `2s -> 4s -> 8s -> 16s -> 30s`
/// backoff schedule.
pub fn patience_sse_stream<F, Fut, S, E>(
    patience_budget: Duration,
    initial_retry_after: Option<u64>,
    protocol: PatienceProtocol,
    attempt_fn: F,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = PatienceAttempt<S>> + Send + 'static,
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    patience_sse_stream_with_delays(
        patience_budget,
        initial_retry_after,
        protocol,
        PATIENCE_BACKOFF_SECS
            .iter()
            .map(|&s| Duration::from_secs(s))
            .collect(),
        attempt_fn,
    )
}

/// Internal/testable variant accepting an explicit `Duration` backoff schedule.
pub fn patience_sse_stream_with_delays<F, Fut, S, E>(
    patience_budget: Duration,
    initial_retry_after: Option<u64>,
    protocol: PatienceProtocol,
    schedule: Vec<Duration>,
    mut attempt_fn: F,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = PatienceAttempt<S>> + Send + 'static,
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let deadline = Instant::now() + patience_budget;
        let mut attempt = 0usize;
        let mut retry_hint = initial_retry_after;
        let mut last_msg =
            "All upstream providers remained transiently overloaded during patience wait".to_string();

        loop {
            let now = Instant::now();
            if now >= deadline {
                let _ = tx
                    .send(Ok(build_patience_error_sse(protocol, &last_msg)))
                    .await;
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let base = schedule
                .get(attempt.min(schedule.len().saturating_sub(1)))
                .copied()
                .unwrap_or(Duration::from_secs(2));
            let max_step = schedule.last().copied().unwrap_or(Duration::from_secs(30));
            let hinted = retry_hint
                .filter(|&h| h > 0)
                .map(|h| Duration::from_secs(h).min(max_step))
                .unwrap_or(base);
            let sleep_dur = base.max(hinted).min(remaining);

            // Emit SSE keepalive comment before sleeping; abort if client disconnected.
            if tx
                .send(Ok(Bytes::from_static(SSE_KEEPALIVE_BYTES)))
                .await
                .is_err()
            {
                break;
            }
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                _ = tokio::time::sleep(sleep_dur) => {}
            }

            let outcome = tokio::select! {
                biased;
                _ = tx.closed() => break,
                res = attempt_fn() => res,
            };

            match outcome {
                PatienceAttempt::Recovered(mut upstream) => {
                    loop {
                        let next_item = tokio::select! {
                            biased;
                            _ = tx.closed() => None,
                            item = upstream.next() => item,
                        };
                        let Some(item) = next_item else {
                            break;
                        };
                        let mapped = item.map_err(|e| std::io::Error::other(e.to_string()));
                        if tx.send(mapped).await.is_err() {
                            break;
                        }
                    }
                    break;
                }
                PatienceAttempt::TransientOverload {
                    retry_after_secs,
                    message,
                } => {
                    retry_hint = retry_after_secs;
                    if !message.is_empty() {
                        last_msg = message;
                    }
                    attempt = attempt.saturating_add(1);
                }
                PatienceAttempt::Fatal(message) => {
                    let _ = tx
                        .send(Ok(build_patience_error_sse(protocol, &message)))
                        .await;
                    break;
                }
            }
        }
    });

    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}


/// Convert an HTTP `axum::response::Response` returned by a patience retry attempt
/// into a [`PatienceAttempt`], respecting `x-should-retry: false` and `retry-after`.
fn classify_retry_response(
    resp: axum::response::Response,
) -> PatienceAttempt<axum::body::BodyDataStream> {
    let status = resp.status();
    if status.is_success() {
        return PatienceAttempt::Recovered(resp.into_body().into_data_stream());
    }
    let stop_retry = resp
        .headers()
        .get("x-should-retry")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("false"))
        .unwrap_or(false);
    if stop_retry {
        return PatienceAttempt::Fatal(format!(
            "Upstream requested stop retrying (HTTP {})",
            status.as_u16()
        ));
    }
    let retry_after_secs = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if let Some(m) = resp.extensions().get::<PatienceEligible>() {
        return PatienceAttempt::TransientOverload {
            retry_after_secs: m.retry_after_secs.or(retry_after_secs),
            message: format!(
                "Upstream still transiently overloaded (HTTP {})",
                status.as_u16()
            ),
        };
    }
    PatienceAttempt::Fatal(format!(
        "Upstream returned non-patience-eligible HTTP {}",
        status.as_u16()
    ))
}


/// In-memory response extension marking a response as eligible for SSE patience
/// retry waiting (never serialized onto the wire).
#[derive(Debug, Clone, Copy)]
pub struct PatienceEligible {
    pub retry_after_secs: Option<u64>,
}

/// Tag `resp` with [`PatienceEligible`] when `kind` and `retry_after_secs` qualify
/// for transient overload SSE patience waiting.
pub fn mark_if_eligible(
    resp: &mut axum::response::Response,
    kind: &GatewayErrorKind,
    retry_after_secs: Option<u64>,
) {
    if is_patience_eligible(kind, retry_after_secs) {
        resp.extensions_mut()
            .insert(PatienceEligible { retry_after_secs });
    }
}

/// Inspect `resp` for a [`PatienceEligible`] extension marker and return its
/// `retry_after_secs` hint + `x-ponyllm-request-id` if eligible.
pub fn extract_patience_eligible(resp: &axum::response::Response) -> Option<(Option<u64>, String)> {
    let marker = resp.extensions().get::<PatienceEligible>()?;
    let req_id = resp
        .headers()
        .get("x-ponyllm-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    Some((marker.retry_after_secs, req_id))
}

/// Build an HTTP 200 SSE response that emits `: keepalive\n` during bounded
/// exponential backoff while retrying `retry_fn` until recovery or budget expiry.
pub fn build_patience_sse_response<F, Fut>(
    budget: Duration,
    initial_retry_after: Option<u64>,
    protocol: PatienceProtocol,
    request_id: &str,
    mut retry_fn: F,
) -> axum::response::Response
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = axum::response::Response> + Send + 'static,
{
    let stream = patience_sse_stream(budget, initial_retry_after, protocol, move || {
        let fut = retry_fn();
        async move { classify_retry_response(fut.await) }
    });
    let mut builder = axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
        .header(axum::http::header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no");
    if let Ok(v) = axum::http::HeaderValue::from_str(request_id) {
        builder = builder.header("x-ponyllm-request-id", v);
    }
    builder
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| {
            axum::response::Response::new(axum::body::Body::from(
                build_patience_error_sse(protocol, "Failed to construct patience SSE response"),
            ))
        })
}


/// Execute a streaming route handler with optional SSE keepalive patience waiting.
/// When `is_stream` is false or `patience_secs == 0`, invokes `call` once directly
/// without cloning `req`/`headers`.
pub async fn run_with_patience<Req, F, Fut>(
    state: std::sync::Arc<crate::AppState>,
    headers: axum::http::HeaderMap,
    req: Req,
    is_stream: bool,
    protocol: PatienceProtocol,
    call: F,
) -> axum::response::Response
where
    Req: Clone + Send + Sync + 'static,
    F: Fn(std::sync::Arc<crate::AppState>, axum::http::HeaderMap, Req) -> Fut
        + Clone
        + Send
        + Sync
        + 'static,
    Fut: Future<Output = axum::response::Response> + Send + 'static,
{
    let budget = if is_stream {
        effective_patience_budget(state.config.read().patience_secs)
    } else {
        None
    };
    let retry_ctx = budget.map(|b| (b, state.clone(), headers.clone(), req.clone()));
    let resp = call(state, headers, req).await;
    if let (Some((b, st, hdrs, rq)), Some((ra, rid))) = (retry_ctx, extract_patience_eligible(&resp)) {
        return build_patience_sse_response(b, ra, protocol, &rid, move || {
            call(st.clone(), hdrs.clone(), rq.clone())
        });
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn patience_eligibility_allows_transient_and_rejects_far_reset_or_quota() {
        assert!(is_patience_eligible(
            &GatewayErrorKind::RateLimitExceeded {
                retry_after: Some(Duration::from_secs(10))
            },
            Some(10)
        ));
        assert!(is_patience_eligible(
            &GatewayErrorKind::UpstreamUnavailable,
            None
        ));
        assert!(!is_patience_eligible(
            &GatewayErrorKind::RateLimitExceeded {
                retry_after: Some(Duration::from_secs(600))
            },
            Some(600)
        ));
        assert!(!is_patience_eligible(
            &GatewayErrorKind::QuotaExhausted,
            Some(5)
        ));
        assert!(!is_patience_eligible(
            &GatewayErrorKind::ClientBadRequest,
            None
        ));
    }

    #[test]
    fn backoff_schedule_caps_to_remaining_and_max_step() {
        assert_eq!(
            next_patience_delay(0, Duration::from_secs(60), None, PATIENCE_BACKOFF_SECS),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            next_patience_delay(4, Duration::from_secs(60), None, PATIENCE_BACKOFF_SECS),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            next_patience_delay(4, Duration::from_secs(10), None, PATIENCE_BACKOFF_SECS),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            next_patience_delay(0, Duration::ZERO, None, PATIENCE_BACKOFF_SECS),
            None
        );
    }

    #[tokio::test]
    async fn patience_stream_emits_keepalive_and_pipes_recovered_stream() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let stream = patience_sse_stream_with_delays(
            Duration::from_millis(500),
            None,
            PatienceProtocol::OpenAiChat,
            vec![Duration::from_millis(10), Duration::from_millis(15)],
            move || {
                let calls_clone = calls_clone.clone();
                async move {
                    let n = calls_clone.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        PatienceAttempt::TransientOverload {
                            retry_after_secs: None,
                            message: "still busy".into(),
                        }
                    } else {
                        let recovered = futures_util::stream::iter(vec![
                            Ok::<Bytes, std::io::Error>(Bytes::from_static(
                                b"data: {\"id\":\"ok\"}\n\ndata: [DONE]\n\n",
                            )),
                        ]);
                        PatienceAttempt::Recovered(recovered)
                    }
                }
            },
        );

        let chunks: Vec<Bytes> = stream.map(|r| r.unwrap()).collect().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(chunks[0].as_ref(), SSE_KEEPALIVE_BYTES);
        assert_eq!(chunks[1].as_ref(), SSE_KEEPALIVE_BYTES);
        assert!(std::str::from_utf8(&chunks[2])
            .unwrap()
            .contains("\"id\":\"ok\""));
    }

    #[tokio::test]
    async fn patience_stream_emits_terminal_error_when_budget_expires() {
        let stream = patience_sse_stream_with_delays(
            Duration::from_millis(45),
            None,
            PatienceProtocol::OpenAiChat,
            vec![Duration::from_millis(20)],
            || async {
                PatienceAttempt::<futures_util::stream::Empty<Result<Bytes, std::io::Error>>>::TransientOverload {
                    retry_after_secs: None,
                    message: "overloaded".into(),
                }
            },
        );

        let chunks: Vec<Bytes> = stream.map(|r| r.unwrap()).collect().await;
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].as_ref(), SSE_KEEPALIVE_BYTES);
        let last = std::str::from_utf8(chunks.last().unwrap()).unwrap();
        assert!(last.contains("patience_exhausted"));
        assert!(last.contains("data: [DONE]"));
    }

    #[tokio::test]
    async fn patience_stream_cancels_sleep_immediately_on_client_disconnect() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let mut stream = Box::pin(patience_sse_stream_with_delays(
            Duration::from_secs(30),
            None,
            PatienceProtocol::OpenAiChat,
            vec![Duration::from_secs(10)],
            move || {
                let calls_clone = calls_clone.clone();
                async move {
                    calls_clone.fetch_add(1, Ordering::SeqCst);
                    PatienceAttempt::<futures_util::stream::Empty<Result<Bytes, std::io::Error>>>::Fatal("done".into())
                }
            },
        ));
        // Receive the initial keepalive, then drop the stream mid-10s-sleep.
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.as_ref(), SSE_KEEPALIVE_BYTES);
        drop(stream);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0, "dropped client must cancel sleep before retry");
    }

    #[test]
    fn classify_retry_response_rejects_unmarked_429_and_500() {
        let unmarked_429 = axum::response::Response::builder()
            .status(axum::http::StatusCode::TOO_MANY_REQUESTS)
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(matches!(
            classify_retry_response(unmarked_429),
            PatienceAttempt::Fatal(_)
        ));

        let mut marked_429 = axum::response::Response::builder()
            .status(axum::http::StatusCode::TOO_MANY_REQUESTS)
            .body(axum::body::Body::empty())
            .unwrap();
        mark_if_eligible(
            &mut marked_429,
            &GatewayErrorKind::RateLimitExceeded {
                retry_after: Some(Duration::from_secs(5)),
            },
            Some(5),
        );
        assert!(matches!(
            classify_retry_response(marked_429),
            PatienceAttempt::TransientOverload { .. }
        ));
    }
}
