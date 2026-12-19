use ponyllm_core::telemetry::{
    EventEnvelope, FlightFrame, FlightRecorder, GatewayEvent, Projection, StreamFlowDetail,
};
use std::sync::Arc;
use std::time::Duration;

fn latency_of(env: &EventEnvelope) -> Duration {
    Duration::from_secs_f64((env.elapsed_ms / 1000.0).max(0.0))
}

fn resolve_key_id(key_id: &Option<String>, provider: &str) -> String {
    key_id
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| provider.to_string())
}

/// Derives the legacy black-box frames from the event log.
/// The ONLY writer of [`FlightRecorder`]; keeps recorder endpoint shapes stable
/// while business code emits events exactly once.
pub struct FrameConverter {
    recorder: Arc<FlightRecorder>,
}

impl FrameConverter {
    pub fn new(recorder: Arc<FlightRecorder>) -> Self {
        Self { recorder }
    }
}

impl Projection for FrameConverter {
    fn apply(&self, env: &EventEnvelope) {
        let frame = match &env.event {
            GatewayEvent::UpstreamAttemptFailed {
                key_id,
                attempt,
                status_code,
                summary,
                detail,
                latency_ms,
                request_snippet,
                ..
            } => {
                let provider = env.provider.clone();
                let key = if key_id.is_empty() {
                    provider.clone().unwrap_or_default()
                } else {
                    key_id.clone()
                };
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider,
                    model: env.model.clone(),
                    key_id: key,
                    raw_key: None,
                    attempt: Some(*attempt),
                    status_code: *status_code,
                    latency: Duration::from_secs_f64((latency_ms / 1000.0).max(0.0)),
                    error: Some(summary.clone()),
                    request_snippet: request_snippet.clone(),
                    response_snippet: detail.clone(),
                    prompt_tokens: None,
                    completion_tokens: None,
                    cached_tokens: None,
                    ttft_ms: None,
                    downstream_ttft_ms: None,
                    stream_flow: None,
                }
            }
            GatewayEvent::StreamStarted {
                key_id,
                request_snippet,
            } => {
                let provider = env.provider.clone().unwrap_or_default();
                let resolved_key = resolve_key_id(key_id, &provider);
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider: Some(provider),
                    model: env.model.clone(),
                    key_id: resolved_key,
                    raw_key: None,
                    attempt: None,
                    status_code: Some(200),
                    latency: latency_of(env),
                    error: None,
                    request_snippet: request_snippet.clone(),
                    response_snippet: Some("[STREAM_STARTED]".to_string()),
                    prompt_tokens: None,
                    completion_tokens: None,
                    cached_tokens: None,
                    ttft_ms: None,
                    downstream_ttft_ms: None,
                    stream_flow: None,
                }
            }
            GatewayEvent::StreamCompleted {
                key_id,
                flow,
                request_snippet,
                response_snippet,
                ..
            } => {
                let provider = env.provider.clone().unwrap_or_default();
                let resolved_key = resolve_key_id(key_id, &provider);
                let detail = StreamFlowDetail::from(flow);
                let summary = response_snippet.clone().unwrap_or_else(|| {
                    format!(
                        "[STREAM_COMPLETED chunks={} bytes={} ttlb_ms={:.0} max_gap_ms={:.0} stalls={}]",
                        flow.chunks,
                        flow.bytes,
                        flow.ttlb_ms,
                        flow.max_gap_ms.unwrap_or(0.0),
                        flow.stall_count,
                    )
                });
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider: Some(provider),
                    model: env.model.clone(),
                    key_id: resolved_key,
                    raw_key: None,
                    attempt: None,
                    status_code: Some(200),
                    latency: latency_of(env),
                    error: None,
                    request_snippet: request_snippet.clone(),
                    response_snippet: Some(summary),
                    prompt_tokens: Some(flow.prompt_tokens),
                    completion_tokens: Some(flow.completion_tokens),
                    cached_tokens: Some(flow.cached_tokens),
                    ttft_ms: flow.ttft_ms,
                    downstream_ttft_ms: flow.downstream_ttft_ms,
                    stream_flow: Some(detail),
                }
            }
            GatewayEvent::StreamFailed {
                key_id,
                error,
                flow,
                request_snippet,
                ..
            } => {
                let provider = env.provider.clone().unwrap_or_default();
                let resolved_key = resolve_key_id(key_id, &provider);
                // `env.elapsed_ms` is already in milliseconds.
                let latency_ms = env.elapsed_ms.max(0.0).round() as u64;
                let tag = crate::streaming::classify_stream_timeout_tag(error, latency_ms);
                let tagged = if tag == "transport" {
                    error.clone()
                } else {
                    format!("[timeout:{}] {}", tag, error)
                };
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider: Some(provider),
                    model: env.model.clone(),
                    key_id: resolved_key,
                    raw_key: None,
                    attempt: None,
                    status_code: None,
                    latency: latency_of(env),
                    error: Some(tagged),
                    request_snippet: request_snippet.clone(),
                    response_snippet: None,
                    prompt_tokens: flow.as_ref().map(|f| f.prompt_tokens),
                    completion_tokens: flow.as_ref().map(|f| f.completion_tokens),
                    cached_tokens: flow.as_ref().map(|f| f.cached_tokens),
                    ttft_ms: flow.as_ref().and_then(|f| f.ttft_ms),
                    downstream_ttft_ms: flow.as_ref().and_then(|f| f.downstream_ttft_ms),
                    stream_flow: flow.as_ref().map(StreamFlowDetail::from),
                }
            }
            GatewayEvent::StreamCancelled {
                key_id,
                chunks,
                bytes,
                ttlb_ms,
                request_snippet,
            } => {
                let provider = env.provider.clone().unwrap_or_default();
                let resolved_key = resolve_key_id(key_id, &provider);
                let detail = StreamFlowDetail {
                    ttlb_ms: Some(*ttlb_ms),
                    chunks: Some(*chunks),
                    bytes: Some(*bytes),
                    ..Default::default()
                };
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider: Some(provider),
                    model: env.model.clone(),
                    key_id: resolved_key,
                    raw_key: None,
                    attempt: None,
                    status_code: Some(499),
                    latency: Duration::from_secs_f64((ttlb_ms / 1000.0).max(0.0)),
                    error: Some(format!(
                        "client disconnected after {} chunks ({} bytes)",
                        chunks, bytes
                    )),
                    request_snippet: request_snippet.clone(),
                    response_snippet: Some(format!(
                        "[STREAM_CANCELLED chunks={} bytes={} ttlb_ms={:.0}]",
                        chunks, bytes, ttlb_ms
                    )),
                    prompt_tokens: None,
                    completion_tokens: None,
                    cached_tokens: None,
                    ttft_ms: None,
                    downstream_ttft_ms: None,
                    stream_flow: Some(detail),
                }
            }
            GatewayEvent::RequestCompleted {
                key_id,
                status_code,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                request_snippet,
                response_snippet,
                ..
            } => {
                let provider = env.provider.clone().unwrap_or_default();
                let resolved_key = resolve_key_id(key_id, &provider);
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider: Some(provider),
                    model: env.model.clone(),
                    key_id: resolved_key,
                    raw_key: None,
                    attempt: None,
                    status_code: Some(*status_code),
                    latency: latency_of(env),
                    error: None,
                    request_snippet: request_snippet.clone(),
                    response_snippet: response_snippet.clone(),
                    prompt_tokens: Some(*prompt_tokens),
                    completion_tokens: Some(*completion_tokens),
                    cached_tokens: Some(*cached_tokens),
                    ttft_ms: None,
                    downstream_ttft_ms: None,
                    stream_flow: None,
                }
            }
            GatewayEvent::RequestFailed {
                status_code,
                error,
                request_snippet,
                ..
            } => {
                let provider = env.provider.clone();
                let key_id = match &provider {
                    Some(p) => p.clone(),
                    None => match &env.model {
                        Some(m) => format!("exhausted:{m}"),
                        None => "all_providers_failed".to_string(),
                    },
                };
                FlightFrame {
                    request_id: env.request_id.clone(),
                    endpoint: env.endpoint.clone(),
                    provider,
                    model: env.model.clone(),
                    key_id,
                    raw_key: None,
                    attempt: None,
                    status_code: Some(*status_code),
                    latency: latency_of(env),
                    error: Some(error.clone()),
                    request_snippet: request_snippet.clone(),
                    response_snippet: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                    cached_tokens: None,
                    ttft_ms: None,
                    downstream_ttft_ms: None,
                    stream_flow: None,
                }
            }
            _ => return,
        };
        self.recorder.record(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ponyllm_core::telemetry::{StageTimings, StreamFlowSample};

    fn make_env(request_id: &str, elapsed_ms: f64, event: GatewayEvent) -> EventEnvelope {
        EventEnvelope {
            seq: 1,
            request_id: request_id.to_string(),
            session_id: None,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            endpoint: "/v1/chat/completions".to_string(),
            wall_ms: 1_700_000_000_000,
            elapsed_ms,
            event,
        }
    }

    #[test]
    fn stream_failed_uses_elapsed_ms_without_1000x_scaling() {
        let recorder = Arc::new(FlightRecorder::new(8));
        let conv = FrameConverter::new(recorder.clone());

        conv.apply(&make_env(
            "req-fast-fail",
            250.0,
            GatewayEvent::StreamFailed {
                key_id: Some("key-prod-1".to_string()),
                error: "connection reset by peer".to_string(),
                flow: None,
                stages: StageTimings::default(),
                request_snippet: Some(r#"{"model":"gpt-4o"}"#.to_string()),
            },
        ));

        let frame = recorder.get_frame("req-fast-fail").expect("frame recorded");
        assert_eq!(frame.key_id, "key-prod-1");
        assert_eq!(frame.latency_ms, 250);
        assert_eq!(frame.error.as_deref(), Some("connection reset by peer"));
    }

    #[test]
    fn stream_cancelled_updates_started_frame_and_preserves_snippet() {
        let recorder = Arc::new(FlightRecorder::new(8));
        let conv = FrameConverter::new(recorder.clone());

        conv.apply(&make_env(
            "req-cancel-1",
            12.0,
            GatewayEvent::StreamStarted {
                key_id: Some("key-alpha".to_string()),
                request_snippet: Some(r#"{"prompt":"hello"}"#.to_string()),
            },
        ));
        conv.apply(&make_env(
            "req-cancel-1",
            450.0,
            GatewayEvent::StreamCancelled {
                key_id: Some("key-alpha".to_string()),
                chunks: 4,
                bytes: 512,
                ttlb_ms: 450.0,
                request_snippet: None,
            },
        ));

        let frames = recorder.get_recent_frames();
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!(f.status_code, Some(499));
        assert_eq!(f.key_id, "key-alpha");
        assert_eq!(f.request_snippet.as_deref(), Some(r#"{"prompt":"hello"}"#));
        assert!(f
            .response_snippet
            .as_deref()
            .unwrap_or_default()
            .starts_with("[STREAM_CANCELLED"));
        assert!(f.error.as_deref().unwrap_or_default().contains("4 chunks"));
        assert_eq!(f.stream_flow.as_ref().and_then(|s| s.chunks), Some(4));
    }

    #[test]
    fn completed_frames_preserve_real_key_id_and_fallback_to_provider() {
        let recorder = Arc::new(FlightRecorder::new(8));
        let conv = FrameConverter::new(recorder.clone());

        conv.apply(&make_env(
            "req-ok-key",
            100.0,
            GatewayEvent::RequestCompleted {
                key_id: Some("key-real-42".to_string()),
                status_code: 200,
                latency_ms: 100.0,
                prompt_tokens: 10,
                completion_tokens: 20,
                cached_tokens: 0,
                tps: None,
                request_snippet: None,
                response_snippet: Some("ok".to_string()),
            },
        ));
        conv.apply(&make_env(
            "req-stream-fallback",
            200.0,
            GatewayEvent::StreamCompleted {
                key_id: None,
                flow: StreamFlowSample {
                    ttlb_ms: 200.0,
                    chunks: 2,
                    bytes: 64,
                    ..Default::default()
                },
                stages: StageTimings::default(),
                request_snippet: None,
                response_snippet: None,
            },
        ));

        assert_eq!(
            recorder.get_frame("req-ok-key").unwrap().key_id,
            "key-real-42"
        );
        assert_eq!(
            recorder.get_frame("req-stream-fallback").unwrap().key_id,
            "openai"
        );
    }
}
