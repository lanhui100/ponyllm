//! SSE streaming helpers.
//!
//! The gateway must translate between OpenAI Chat Completions SSE and Anthropic
//! Messages SSE, and must *not* re-wrap already-prefixed upstream SSE frames.
//!
//! Upstream responses arrive as raw byte streams that are already SSE-framed
//! (`data: {...}\n\n` for OpenAI, `event: ...\ndata: {...}\n\n` for Anthropic).
//! This module provides:
//! - a tiny incremental SSE parser (`sse_event_stream`) so frames that are split
//!   across network chunks are reassembled and consumed one event at a time;
//! - OpenAI->Anthropic and Anthropic->OpenAI event translators that reuse the
//!   streaming FSMs from `ponyllm-protocol::translator::stream`.
//!
//! Bug fix background: the handlers previously wrapped every upstream byte chunk
//! in `axum::response::sse::Event::default().data(bytes)`, which produced
//! `data: data: {...}` double prefixes for OpenAI streams and silently returned
//! OpenAI `chat.completion.chunk` frames to Anthropic clients (broken event types).

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use parking_lot::Mutex;
use ponyllm_core::telemetry::{
    gap_percentiles, EventBus, EventCtx, GatewayEvent, StageTimings, StreamFlowSample,
};
use ponyllm_protocol::anthropic::messages::MessageStreamEvent;
use ponyllm_protocol::openai::chat::ChatCompletionChunk;
use ponyllm_protocol::openai::responses::ResponseStreamEvent;
use ponyllm_protocol::translator::{
    antigravity_chunk_to_chat_chunk, gemini_chat_id, gemini_chunk_to_chat_chunk,
    gemini_terminal_chunk, AnthropicStreamToChatFsm, AnthropicToResponsesFsm,
    ChatStreamToAnthropicFsm, ChatToResponsesFsm, ResponsesToAnthropicFsm, ResponsesToChatFsm,
};
use std::sync::Arc;
use std::time::Instant;

/// A single parsed SSE frame.
#[derive(Debug, Clone)]
pub struct SseEvent {
    /// The `event:` field; defaults to `"message"` when absent (OpenAI style).
    pub event: String,
    /// The concatenated `data:` payload lines.
    pub data: String,
}

/// Unified mid-stream error projected by [`stall_guard`]: either the upstream
/// transport error (carried as text) or a tail-stall timeout. Translators are
/// generic over their error type, so wrapping the raw upstream byte stream
/// with [`stall_guard`] normalizes `reqwest::Error` into this type and lets
/// the telemetry layer attach a stable timeout tag.
#[derive(Debug)]
pub enum StallError {
    /// Upstream transport error detail (the `Display` of the original error).
    Transport(String),
    /// The upstream stopped producing bytes (and heartbeats) for longer than
    /// the configured idle budget after response headers were committed.
    Stall { idle: std::time::Duration },
}

impl std::fmt::Display for StallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StallError::Transport(detail) => write!(f, "upstream transport error: {}", detail),
            StallError::Stall { idle } => {
                write!(f, "upstream stream stalled after {:?} without bytes", idle)
            }
        }
    }
}

impl std::error::Error for StallError {}

/// Default tail-stall budget: if the upstream stops producing bytes (and
/// heartbeats) for this long after headers were committed, the stream is
/// judged dead. Far smaller than the 20-minute total budget, so a genuinely
/// dead upstream fails in ~2 minutes instead of pinning the connection for
/// the whole budget.
pub const DEFAULT_TAIL_STALL_IDLE: std::time::Duration = std::time::Duration::from_secs(120);

/// Default heartbeat interval for downstream SSE streams: if no chunk is emitted to the downstream
/// client for this duration (e.g. during deep thinking or upstream model scheduling), an SSE comment
/// (`: ping\n`) is sent to keep the downstream connection alive (single newline matches magpie's `sseWriter.comment`).
pub const DEFAULT_DOWNSTREAM_HEARTBEAT_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(15);

/// Wrap a downstream byte stream so that if no chunk is emitted for longer than `interval`,
/// an SSE comment keepalive line (`: ping\n`) is yielded to maintain connection activity
/// without disturbing SSE JSON stream parsers.
pub fn downstream_heartbeat_guard<S, E>(
    stream: S,
    interval: std::time::Duration,
) -> futures_util::stream::BoxStream<'static, Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    futures_util::stream::unfold(
        (stream, interval, false),
        |(mut inner, interval, done)| async move {
            if done {
                return None;
            }
            loop {
                match tokio::time::timeout(interval, inner.next()).await {
                    Ok(Some(Ok(bytes))) => {
                        return Some((Ok(bytes), (inner, interval, false)));
                    }
                    Ok(Some(Err(err))) => {
                        return Some((Err(err), (inner, interval, true)));
                    }
                    Ok(None) => {
                        return None;
                    }
                    Err(_elapsed) => {
                        // Heartbeat deadline elapsed without any chunk from inner stream.
                        // Yield an SSE comment ping and re-arm the loop with the same inner stream.
                        let ping = Bytes::from_static(b": ping\n");
                        return Some((Ok(ping), (inner, interval, false)));
                    }
                }
            }
        },
    )
    .boxed()
}

/// Zero-allocation byte state machine that tracks SSE comment lines across
/// arbitrary TCP/HTTP chunk boundaries so a split `: keepalive\n` comment never
/// resets the upstream stall watchdog.
struct SsePayloadScanner {
    at_line_start: bool,
    in_comment_line: bool,
}

impl SsePayloadScanner {
    fn new() -> Self {
        Self {
            at_line_start: true,
            in_comment_line: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> bool {
        let mut saw_substantive = false;
        for &b in chunk {
            if b == b'\n' {
                self.at_line_start = true;
                self.in_comment_line = false;
                continue;
            }
            if b == b'\r' {
                continue;
            }
            if self.at_line_start {
                if b == b' ' || b == b'\t' {
                    continue;
                }
                self.at_line_start = false;
                if b == b':' {
                    self.in_comment_line = true;
                } else {
                    self.in_comment_line = false;
                    saw_substantive = true;
                }
            } else if !self.in_comment_line {
                saw_substantive = true;
            }
        }
        saw_substantive
    }
}

/// Wrap an upstream byte stream with a tail-stall watchdog and normalize its
/// error type to [`StallError`]. Only chunks containing substantive (non-comment,
/// non-whitespace) payload reset the deadline, so a stalled upstream that only
/// emits `: keepalive` comments still trips `StallError::Stall` within `idle`.
pub fn stall_guard<S, E>(
    stream: S,
    idle: std::time::Duration,
) -> futures_util::stream::BoxStream<'static, Result<Bytes, StallError>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::fmt::Display + Send + 'static,
{
    futures_util::stream::unfold(
        (
            stream,
            idle,
            tokio::time::Instant::now(),
            SsePayloadScanner::new(),
            false,
        ),
        |(mut inner, idle, mut last_substantive, mut scanner, done)| async move {
            if done {
                return None;
            }
            let remaining = idle.saturating_sub(last_substantive.elapsed());
            if remaining.is_zero() {
                return Some((
                    Err(StallError::Stall { idle }),
                    (inner, idle, last_substantive, scanner, true),
                ));
            }
            match tokio::time::timeout(remaining, inner.next()).await {
                Ok(Some(Ok(bytes))) => {
                    if scanner.feed(&bytes) {
                        last_substantive = tokio::time::Instant::now();
                    }
                    Some((Ok(bytes), (inner, idle, last_substantive, scanner, false)))
                }
                Ok(Some(Err(e))) => Some((
                    Err(StallError::Transport(e.to_string())),
                    (inner, idle, last_substantive, scanner, true),
                )),
                Ok(None) => None,
                Err(_elapsed) => Some((
                    Err(StallError::Stall { idle }),
                    (inner, idle, last_substantive, scanner, true),
                )),
            }
        },
    )
    .boxed()
}

/// Stable timeout-symptom tag for a failed stream, attached to flight-recorder
/// error text so operators can tell "total-budget kill" from "tail stall"
/// from "TTFB timeout" without string archaeology.
///
/// The `latency_ms` window for the total-budget suspect mirrors the observed
/// 120002~120004ms cluster that motivated this whole change: a proxy/egress
/// hard cap (Vercel `maxDuration: 120`) kills the stream at ~120s regardless
/// of the gateway budget, and the kill is indistinguishable from the gateway
/// total-budget timeout except by its elapsed time.
pub fn classify_stream_timeout_tag(error: &str, latency_ms: u64) -> &'static str {
    if error.contains("stalled after") || error.contains("stream stalled") {
        "tail-stall"
    } else if error.contains("upstream TTFB timeout") {
        "ttfb-timeout"
    } else if error.contains("error decoding response body") || error.contains("request timed out")
    {
        // ~120s: a proxy/egress hard cap (Vercel maxDuration) suspect, or the
        // gateway total budget if someone configured it near 120s.
        if (118_000..=124_000).contains(&latency_ms) {
            "total-budget-120s-suspect"
        } else if latency_ms >= 1_190_000 {
            "total-budget"
        } else {
            "transport"
        }
    } else {
        "transport"
    }
}

/// Pass through an upstream SSE byte stream unchanged (same protocol on both
/// ends — e.g. OpenAI upstream -> OpenAI client, or Anthropic upstream ->
/// Anthropic client). The upstream frames are already correctly prefixed, so
/// we must NOT re-wrap them.
pub fn passthrough_sse<S, E>(stream: S) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    stream
}

/// Find the byte length of the first complete SSE event (bounded by a blank line) in `buf`.
fn find_sse_boundary(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < buf.len() {
        // \n\n boundary
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some(i + 2);
        }
        // \r\n\r\n boundary
        if i + 3 < buf.len() && buf[i..i + 4] == [b'\r', b'\n', b'\r', b'\n'] {
            return Some(i + 4);
        }
        i += 1;
    }
    None
}

/// Parse the head block of one SSE frame into an `SseEvent`.
fn parse_event_lines(block: &[u8]) -> SseEvent {
    let text = String::from_utf8_lossy(block);
    let mut event = "message".to_string();
    let mut data = String::new();
    let mut first_data = true;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with(':') {
            continue; // comment line
        }
        if let Some(v) = line.strip_prefix("event:") {
            event = v.strip_prefix(' ').unwrap_or(v).to_string();
        } else if let Some(v) = line.strip_prefix("data:") {
            // W3C SSE: if value starts with a single space, remove it; preserve subsequent spaces (e.g. indentation)
            let val = v.strip_prefix(' ').unwrap_or(v);
            if first_data {
                data.push_str(val);
                first_data = false;
            } else {
                data.push('\n');
                data.push_str(val);
            }
        }
        // id / retry / other fields are ignored (not needed by the translators)
    }
    SseEvent { event, data }
}

/// Maximum buffered bytes for one SSE frame (16 MiB, aligned with magpie's
/// multi-MB SSE scanner budget so large tool calls or long-session deltas are
/// not silently dropped while still bounding gateway memory).
pub const MAX_SSE_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Convert a byte stream into a stream of parsed SSE frames, reassembling
/// frames that are split across network chunks. Trailing bytes at EOF that
/// never formed a blank-line-terminated frame are discarded per SSE semantics
/// rather than emitted as a synthetic event.
pub fn sse_event_stream<S, E>(stream: S) -> impl Stream<Item = Result<SseEvent, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let buffer = BytesMut::new();
    let inner = Box::pin(stream);
    futures_util::stream::unfold(
        (inner, buffer, false),
        |(mut st, mut buf, mut dropping_oversized)| async move {
            loop {
                if dropping_oversized {
                    if let Some(len) = find_sse_boundary(&buf) {
                        let _ = buf.split_to(len);
                        dropping_oversized = false;
                        continue;
                    }
                    if buf.len() > 4 {
                        // Keep the last 3 bytes so a boundary split across chunks is still detected.
                        let keep_from = buf.len() - 3;
                        let _ = buf.split_to(keep_from);
                    }
                } else {
                    if let Some(len) = find_sse_boundary(&buf) {
                        let frame_block = buf.split_to(len);
                        if frame_block.len() > MAX_SSE_FRAME_BYTES {
                            tracing::warn!(
                                frame_bytes = frame_block.len(),
                                limit_bytes = MAX_SSE_FRAME_BYTES,
                                "Dropping oversized SSE frame exceeding MAX_SSE_FRAME_BYTES"
                            );
                            continue;
                        }
                        let evt = parse_event_lines(&frame_block);
                        return Some((Ok(evt), (st, buf, false)));
                    }
                    if buf.len() > MAX_SSE_FRAME_BYTES {
                        tracing::warn!(
                            buffered_bytes = buf.len(),
                            limit_bytes = MAX_SSE_FRAME_BYTES,
                            "Dropping oversized SSE frame exceeding MAX_SSE_FRAME_BYTES; resyncing at next boundary"
                        );
                        dropping_oversized = true;
                        let keep_from = buf.len().saturating_sub(3);
                        let _ = buf.split_to(keep_from);
                        continue;
                    }
                }
                match st.next().await {
                    Some(Ok(bytes)) => buf.extend_from_slice(&bytes),
                    Some(Err(e)) => return Some((Err(e), (st, buf, dropping_oversized))),
                    None => return None,
                }
            }
        },
    )
}

/// Serialize an Anthropic `MessageStreamEvent` as an Anthropic SSE frame
/// (`event: <type>\ndata: <json>\n\n`). Returns `None` for events that should
/// not be forwarded (e.g. `Unknown`).
pub fn anthropic_event_to_sse_bytes(event: &MessageStreamEvent) -> Option<Bytes> {
    let type_name = match event {
        MessageStreamEvent::MessageStart { .. } => "message_start",
        MessageStreamEvent::ContentBlockStart { .. } => "content_block_start",
        MessageStreamEvent::ContentBlockDelta { .. } => "content_block_delta",
        MessageStreamEvent::ContentBlockStop { .. } => "content_block_stop",
        MessageStreamEvent::MessageDelta { .. } => "message_delta",
        MessageStreamEvent::MessageStop => "message_stop",
        MessageStreamEvent::Ping => "ping",
        MessageStreamEvent::Error { .. } => "error",
        MessageStreamEvent::Unknown => return None,
    };
    let data = serde_json::to_string(event).ok()?;
    Some(Bytes::from(format!(
        "event: {}\ndata: {}\n\n",
        type_name, data
    )))
}

/// Serialize a Responses `ResponseStreamEvent` as an SSE frame
/// (`event: <type>\ndata: <json>\n\n`). Returns `None` for `Unknown`.
pub fn responses_event_to_sse_bytes(event: &ResponseStreamEvent) -> Option<Bytes> {
    let type_name = match event {
        ResponseStreamEvent::ResponseCreated { .. } => "response.created",
        ResponseStreamEvent::ResponseInProgress { .. } => "response.in_progress",
        ResponseStreamEvent::ResponseDone { .. } => "response.done",
        ResponseStreamEvent::OutputItemAdded { .. } => "response.output_item.added",
        ResponseStreamEvent::OutputItemDone { .. } => "response.output_item.done",
        ResponseStreamEvent::ContentPartAdded { .. } => "response.content_part.added",
        ResponseStreamEvent::ContentPartDone { .. } => "response.content_part.done",
        ResponseStreamEvent::TextDelta(_) => "response.text.delta",
        ResponseStreamEvent::OutputTextDelta(_) => "response.output_text.delta",
        ResponseStreamEvent::OutputTextDone(_) => "response.output_text.done",
        ResponseStreamEvent::ReasoningTextDelta(_) => "response.reasoning_text.delta",
        ResponseStreamEvent::ReasoningSummaryPartAdded(_) => {
            "response.reasoning_summary_part.added"
        }
        ResponseStreamEvent::ReasoningSummaryTextDelta(_) => {
            "response.reasoning_summary_text.delta"
        }
        ResponseStreamEvent::ReasoningSummaryTextDone(_) => {
            "response.reasoning_summary_text.done"
        }
        ResponseStreamEvent::ReasoningSummaryPartDone(_) => {
            "response.reasoning_summary_part.done"
        }
        ResponseStreamEvent::FunctionCallArgumentsDelta(_) => {
            "response.function_call_arguments.delta"
        }
        ResponseStreamEvent::Completed { .. } => "response.completed",
        ResponseStreamEvent::Incomplete { .. } => "response.incomplete",
        ResponseStreamEvent::Failed { .. } => "response.failed",
        ResponseStreamEvent::Unknown => return None,
    };
    let data = serde_json::to_string(event).ok()?;
    Some(Bytes::from(format!(
        "event: {}\ndata: {}\n\n",
        type_name, data
    )))
}

/// Translate an upstream **Responses** SSE byte stream into **OpenAI Chat** SSE
/// frames. Used by `/v1/chat/completions` with a Responses-native upstream.
///
/// Upstream `response.failed` handling: the protocol FSM projects the failure
/// (with its upstream code/message) into `Err(ProtocolError::Conversion)` and
/// latches itself done, so this bridge marks the stream stopped, pushes one
/// stream error item retaining `e.to_string()` (which `wrap_telemetry_stream`
/// records as `StreamFailed`), and emits no terminal stop chunk — the EOF tail
/// then sends only `data: [DONE]`.
///
/// Constraint: this branch runs after response headers are already committed,
/// so the gateway can no longer swap keys or fail over to another provider;
/// surfacing the failure mid-stream (telemetry + truncated stream) is the only
/// option, and retry relies on the client resending the request, which triggers
/// a fresh route.
///
/// Transport errors (`E`) and FSM failures are projected into one concrete
/// error type because the FSM failure carries no `E` value to forward.
#[derive(Debug)]
pub enum ResponsesChatStreamError {
    /// Upstream transport error detail (the `Display` of the original `E`).
    Transport(String),
    /// Upstream `response.failed` detail (`ProtocolError::Conversion` display,
    /// carrying the upstream code/message).
    UpstreamFailed(String),
}

impl std::fmt::Display for ResponsesChatStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResponsesChatStreamError::Transport(detail) => {
                write!(f, "upstream transport error: {}", detail)
            }
            ResponsesChatStreamError::UpstreamFailed(detail) => {
                write!(f, "upstream response failed: {}", detail)
            }
        }
    }
}

impl std::error::Error for ResponsesChatStreamError {}

pub fn responses_sse_to_chat_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, ResponsesChatStreamError>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(ResponsesToChatFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, ResponsesChatStreamError>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else if let Ok(msge) = serde_json::from_str::<ResponseStreamEvent>(data) {
                    // Upstream `response.failed` surfaces here as
                    // `Err(ProtocolError::Conversion)` carrying the upstream
                    // code/message: mark stopped, push one stream error item
                    // (never synthesize a stop chunk), EOF then sends only
                    // `data: [DONE]`.
                    match fsm_flat.lock().process_event(msge) {
                        Ok(chunks) => {
                            for c in chunks {
                                if c.choices.iter().any(|ch| ch.finish_reason.is_some()) {
                                    stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                                if let Ok(json) = serde_json::to_string(&c) {
                                    out.push(Ok(Bytes::from(format!("data: {}\n\n", json))));
                                }
                            }
                        }
                        Err(e) => {
                            stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            out.push(Err(ResponsesChatStreamError::UpstreamFailed(e.to_string())));
                        }
                    }
                }
            }
            Err(e) => {
                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.push(Err(ResponsesChatStreamError::Transport(e.to_string())));
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<
                Box<
                    dyn futures_util::Stream<Item = Result<Bytes, ResponsesChatStreamError>> + Send,
                >,
            >)
    });

    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(chunk) = fsm.lock().finish_if_open() {
                    if let Ok(json) = serde_json::to_string(&chunk) {
                        buf.extend_from_slice(format!("data: {}\n\n", json).as_bytes());
                    }
                }
            }
            buf.extend_from_slice(b"data: [DONE]\n\n");
            Ok::<_, ResponsesChatStreamError>(Bytes::from(buf))
        }))
        .boxed()
}

/// Translate an upstream **OpenAI Chat** SSE byte stream into **Responses** SSE
/// frames. Used by `/v1/responses` with a Chat-native upstream.
pub fn chat_sse_to_responses_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(ChatToResponsesFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else if let Ok(chunk) = serde_json::from_str::<ChatCompletionChunk>(data) {
                    if let Ok(events) = fsm_flat.lock().process_chunk(chunk) {
                        for e in events {
                            if matches!(
                                e,
                                ResponseStreamEvent::Completed { .. }
                                    | ResponseStreamEvent::Incomplete { .. }
                            ) {
                                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            if let Some(b) = responses_event_to_sse_bytes(&e) {
                                out.push(Ok(b));
                            }
                        }
                    }
                }
            }
            Err(_e) => {
                // R-SS-22: an upstream abort must not truncate the client body. The error is
                // dropped here and the EOF tail below still closes the open items and emits a
                // documented terminal event, so conformant SDK clients never hang and never see a
                // malformed stream.
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                // R-SS-22: close every open item and append exactly one terminal event.
                for e in fsm.lock().finish_open_events() {
                    if let Some(b) = responses_event_to_sse_bytes(&e) {
                        buf.extend_from_slice(&b);
                    }
                }
            }
            Ok::<_, E>(Bytes::from(buf))
        }))
        .boxed()
}

/// Translate an upstream **Responses** SSE byte stream into **Anthropic** SSE
/// frames. Used by `/v1/messages` with a Responses-native upstream.
pub fn responses_sse_to_anthropic_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(ResponsesToAnthropicFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                if let Ok(msge) = serde_json::from_str::<ResponseStreamEvent>(&evt.data) {
                    if let Ok(events) = fsm_flat.lock().process_event(msge) {
                        for e in events {
                            if matches!(e, MessageStreamEvent::MessageStop) {
                                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            if let Some(b) = anthropic_event_to_sse_bytes(&e) {
                                out.push(Ok(b));
                            }
                        }
                    }
                }
            }
            Err(e) => {
                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.push(Err(e));
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    translated
        .chain(futures_util::stream::once(async move {
            let synthetic = if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                match fsm.lock().finish_if_open() {
                    Some(events) => {
                        let mut buf = Vec::new();
                        for e in &events {
                            if let Some(b) = anthropic_event_to_sse_bytes(e) {
                                buf.extend_from_slice(&b);
                            }
                        }
                        Bytes::from(buf)
                    }
                    None => Bytes::new(),
                }
            } else {
                Bytes::new()
            };
            Ok::<_, E>(synthetic)
        }))
        .boxed()
}

/// Translate an upstream **Anthropic** SSE byte stream into **Responses** SSE
/// frames. Used by `/v1/responses` with an Anthropic-native upstream.
pub fn anthropic_sse_to_responses_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(AnthropicToResponsesFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                if let Ok(msge) = serde_json::from_str::<MessageStreamEvent>(&evt.data) {
                    if let Ok(events) = fsm_flat.lock().process_event(msge) {
                        for e in events {
                            if matches!(
                                e,
                                ResponseStreamEvent::Completed { .. }
                                    | ResponseStreamEvent::Incomplete { .. }
                            ) {
                                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            if let Some(b) = responses_event_to_sse_bytes(&e) {
                                out.push(Ok(b));
                            }
                        }
                    }
                }
            }
            Err(_e) => {
                // R-SS-22: an upstream abort must not truncate the client body. The error is
                // dropped here and the EOF tail below still closes the open items and emits a
                // documented terminal event, so conformant SDK clients never hang and never see a
                // malformed stream.
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                // R-SS-22: close every open item and append exactly one terminal event.
                for e in fsm.lock().finish_open_events() {
                    if let Some(b) = responses_event_to_sse_bytes(&e) {
                        buf.extend_from_slice(&b);
                    }
                }
            }
            Ok::<_, E>(Bytes::from(buf))
        }))
        .boxed()
}
pub fn openai_sse_to_anthropic_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(ChatStreamToAnthropicFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    // Track whether the FSM already emitted message_stop; if the upstream never
    // sends a finish_reason chunk, we synthesize the terminal events at EOF so
    // Anthropic clients never hang waiting for the message to conclude.
    // Transport errors latch `stopped` too so EOF never appends success frames.
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else if let Ok(chunk) = serde_json::from_str::<ChatCompletionChunk>(data) {
                    if let Ok(events) = fsm_flat.lock().process_chunk(chunk) {
                        for e in events {
                            if matches!(e, MessageStreamEvent::MessageStop) {
                                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            if let Some(b) = anthropic_event_to_sse_bytes(&e) {
                                out.push(Ok(b));
                            }
                        }
                    }
                }
            }
            Err(_e) => {
                // A-SS-18: an upstream abort must not truncate the client body. The error is
                // dropped here; the EOF tail below closes the open block(s) and guarantees a
                // documented terminal event.
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    // At stream end, guarantee the Anthropic conversation terminates with exactly one documented
    // terminal event — `message_stop` or `error` (A-SS-18) — even when the upstream aborted
    // mid-stream without a finish_reason.
    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                let mut terminal_seen = false;
                if let Some(events) = fsm.lock().finish_if_open() {
                    for e in &events {
                        if matches!(
                            e,
                            MessageStreamEvent::MessageStop | MessageStreamEvent::Error { .. }
                        ) {
                            terminal_seen = true;
                        }
                        if let Some(b) = anthropic_event_to_sse_bytes(e) {
                            buf.extend_from_slice(&b);
                        }
                    }
                }
                if !terminal_seen {
                    // The FSM could not close the conversation (aborted upstream): emit the
                    // documented `error` terminal so conformant clients never hang on a bare
                    // connection close.
                    let err = MessageStreamEvent::Error {
                        error: ponyllm_protocol::anthropic::AnthropicErrorDetail {
                            r#type: "api_error".to_string(),
                            message: "upstream stream ended before completion".to_string(),
                        },
                    };
                    if let Some(b) = anthropic_event_to_sse_bytes(&err) {
                        buf.extend_from_slice(&b);
                    }
                }
            }
            Ok::<_, E>(Bytes::from(buf))
        }))
        .boxed()
}

/// Translate an upstream **Anthropic** SSE byte stream into **OpenAI** SSE
/// frames (`data: {chunk}\n\n`, terminating with `data: [DONE]`). Used by
/// `/v1/chat/completions` when the routed upstream is Anthropic-compatible.
pub fn anthropic_sse_to_openai_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(AnthropicStreamToChatFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else if let Ok(msge) = serde_json::from_str::<MessageStreamEvent>(data) {
                    if let Ok(chunks) = fsm_flat.lock().process_event(msge) {
                        for c in chunks {
                            if c.choices.iter().any(|ch| ch.finish_reason.is_some()) {
                                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            if let Ok(json) = serde_json::to_string(&c) {
                                out.push(Ok(Bytes::from(format!("data: {}\n\n", json))));
                            }
                        }
                    }
                }
            }
            Err(e) => {
                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.push(Err(e));
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    // OpenAI streams must terminate with `data: [DONE]`.
    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(chunk) = fsm.lock().finish_if_open() {
                    if let Ok(json) = serde_json::to_string(&chunk) {
                        buf.extend_from_slice(format!("data: {}\n\n", json).as_bytes());
                    }
                }
            }
            buf.extend_from_slice(b"data: [DONE]\n\n");
            Ok::<_, E>(Bytes::from(buf))
        }))
        .boxed()
}

fn uuid_simple() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}", nanos)
}

/// Inspect an initial Antigravity candidate payload to see if it carries
/// any content (text, thought, or functionCall), or if it is an empty STOP.
pub fn is_antigravity_empty_stop_frame(val: &serde_json::Value) -> bool {
    let target = val.get("response").unwrap_or(val);
    let candidates = match target.get("candidates").and_then(|v| v.as_array()) {
        Some(c) => c,
        None => return false,
    };
    let first = match candidates.first() {
        Some(f) => f,
        None => return false,
    };

    let finish_reason = first.get("finishReason").and_then(|v| v.as_str());
    if finish_reason != Some("STOP") {
        return false;
    }

    // Check if there are any non-empty parts
    if let Some(parts) = first
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for p in parts {
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    return false;
                }
            }
            if p.get("functionCall").is_some() {
                return false;
            }
        }
    }
    true
}

pub fn has_antigravity_content(val: &serde_json::Value) -> bool {
    let target = val.get("response").unwrap_or(val);
    let candidates = match target.get("candidates").and_then(|v| v.as_array()) {
        Some(c) => c,
        None => return false,
    };
    let first = match candidates.first() {
        Some(f) => f,
        None => return false,
    };
    if let Some(parts) = first
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for p in parts {
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    return true;
                }
            }
            if p.get("functionCall").is_some() {
                return true;
            }
        }
    }
    false
}

/// Frame-shape attribution for an Antigravity empty STOP (R1).
///
/// Lets one log line answer: was the terminal frame a bare thought-signature
/// trailer (`signature_only`), did upstream attach token accounting
/// (`had_usage`), and how many warm-up frames (keepalives / role-only /
/// usage-only) preceded it (`skipped_frames` — a large count with zero
/// content means a long thinking warm-up that produced nothing).
/// `finish_reason` is the terminal frame's `finishReason`
/// (`None` for EOF/`[DONE]` termination).
///
/// NOTE: non-empty thought *text* can never appear here: any frame carrying
/// it returns `Ready` via `has_antigravity_content` before the empty-STOP
/// check runs. Thought visibility at the terminal point is therefore only
/// the opaque `thoughtSignature` trailer (`signature_only`), never text.
#[derive(Debug, Clone, Default)]
pub struct EmptyStopShape {
    pub finish_reason: Option<String>,
    pub signature_only: bool,
    pub had_usage: bool,
    pub skipped_frames: usize,
}

/// Describe one parsed Antigravity SSE frame for empty-STOP attribution.
fn describe_antigravity_frame(val: &serde_json::Value) -> EmptyStopShape {
    let target = val.get("response").unwrap_or(val);
    let finish_reason = target
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|c| c.first())
        .and_then(|f| f.get("finishReason"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mut shape = EmptyStopShape {
        finish_reason,
        ..Default::default()
    };
    if target.get("usageMetadata").is_some() {
        shape.had_usage = true;
    }
    let parts = target
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|c| c.first())
        .and_then(|f| f.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array());
    let Some(parts) = parts else {
        return shape;
    };
    if parts.is_empty() {
        return shape;
    }
    let mut all_signature_only = true;
    for p in parts {
        // A "signature-only" part carries a thoughtSignature but no visible
        // payload: empty/missing text and no functionCall. Any non-empty text
        // (thought or visible) or functionCall disqualifies signature-only.
        let text_empty = p
            .get("text")
            .and_then(|v| v.as_str())
            .map(|t| t.is_empty())
            .unwrap_or(true);
        let has_sig = p.get("thoughtSignature").and_then(|v| v.as_str()).is_some();
        let has_call = p.get("functionCall").is_some();
        let has_text = p
            .get("text")
            .and_then(|v| v.as_str())
            .map(|t| !t.is_empty())
            .unwrap_or(false);
        if !(has_sig && text_empty && !has_call) || has_text {
            all_signature_only = false;
        }
    }
    shape.signature_only = all_signature_only;
    shape
}

/// Redact a candidate part for logging: `thoughtSignature` is a ~2KB opaque
/// blob; keep a 16-char prefix so logs stay attributable without the IO cost.
pub fn redact_part_for_log(part: &serde_json::Value) -> serde_json::Value {
    let mut redacted = part.clone();
    if let Some(sig) = redacted.get("thoughtSignature").and_then(|v| v.as_str()) {
        let prefix: String = sig.chars().take(16).collect();
        redacted["thoughtSignature"] =
            serde_json::Value::String(format!("{}…({} chars)", prefix, sig.len()));
    }
    redacted
}

/// Result of inspecting the initial preamble of an upstream Antigravity SSE stream.
pub enum AntigravityPreambleResult<S> {
    /// Preamble contains valid content or sufficient frames; ready to stream downstream.
    Ready {
        /// Buffered raw chunks received during preamble inspection.
        buffered: Vec<Bytes>,
        /// Live tail stream for remaining chunks.
        tail: S,
    },
    /// Upstream completed with finishReason: "STOP" and 0 content bytes across preamble frames.
    TransientEmptyStop {
        frames: usize,
        /// Frame-shape attribution (R1): signature-only trailer flag, usage
        /// attached flag, warm-up skip count, terminal finishReason.
        shape: EmptyStopShape,
    },
    /// Upstream safety block or deterministic error frame.
    DeterministicBlock { reason: String },
    /// Stream ended prematurely before yielding any content or terminal candidate.
    AbruptTermination,
}

/// Default overall wall-clock budget for preamble verification. The verifier
/// only inspects frames until the first content frame, a terminal STOP, or this
/// deadline; keepalive-only warm-up phases (heartbeat pings) no longer force an
/// early `Ready` on a zero-content stream.
pub const DEFAULT_PREAMBLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Minimum number of streaming attempts dedicated to absorbing upstream
/// transient empty-STOP completions. Empty STOPs fail fast in the preamble
/// (no downstream bytes committed, no key fault), so a dedicated budget larger
/// than the generic `max_retries` is cheap and credential-independent.
pub const MIN_EMPTY_STOP_ATTEMPTS: usize = 8;

/// Maximum number of consecutive empty-STOP retries on a single account before
/// failing over to the next candidate key in the pool.
pub const PER_KEY_EMPTY_STOP_MAX_ATTEMPTS: usize = 2;

/// Consecutive early-frame (`frames <= 1`) empty STOPs across distinct keys that flip the verdict
/// from "transient blip, keep retrying" to "deterministic prompt×model zero
/// content, converge early" (R3). Each counted attempt already ran on a fresh
/// key with a fresh upstream requestId (R2), so repetition is evidence, not
/// coincidence.
pub const DETERMINISTIC_EMPTY_STOP_THRESHOLD: usize = 3;

/// Hard cap on the number of pre-commit transparent empty-STOP retry attempts,
/// so a pool-wide empty-STOP epidemic cannot churn through `keys * per-key`
/// unbounded attempts (see `empty_stop_attempt_budget`).
pub const MAX_EMPTY_STOP_ATTEMPTS_CAP: usize = 12;

/// Default request-level wall-clock budget for the pre-commit empty-STOP
/// transparent retry phase. Far smaller than the downstream DSH stream idle
/// timeout (~300s), so a degraded upstream pool can never hold the downstream
/// connection silent past the client's idle watchdog. Overridable per gateway
/// via `empty_stop_total_timeout_secs` (Some(0) disables the bound).
pub const MAX_EMPTY_STOP_TOTAL_DURATION: std::time::Duration = std::time::Duration::from_secs(75);

/// Jittered exponential backoff before a transparent empty-STOP retry.
///
/// `attempt` is 1-based (the first retry waits ~250ms). Base doubles per
/// attempt, capped at 2s, with ±25% jitter derived from wall-clock nanos
/// (deliberately no `rand` dependency). Upstream empty-STOP episodes usually
/// last seconds; retrying instantly N times burns the whole budget inside the
/// outage window, which is exactly how `EMPTY_RESPONSE` used to reach clients.
pub fn empty_stop_retry_delay(attempt: usize) -> std::time::Duration {
    let shift = attempt.saturating_sub(1).min(4);
    let base_ms = 250u64.saturating_mul(1u64 << shift);
    let capped = base_ms.min(2000);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    // Jitter factor in [750, 1250] thousandths → [0.75x, 1.25x].
    let factor_milli = 750 + (nanos % 1000) * 500 / 1000;
    std::time::Duration::from_millis(capped * factor_milli / 1000)
}

/// Unified pre-commit empty-STOP attempt budget shared by the chat / messages /
/// responses routes: at least `MIN_EMPTY_STOP_ATTEMPTS` attempts, at most
/// `MAX_EMPTY_STOP_ATTEMPTS_CAP`, scaled by the key pool but never by
/// `PER_KEY_EMPTY_STOP_MAX_ATTEMPTS` per key (a degraded key gives up after
/// two in-place tries via key rotation, not by inflating the total budget).
pub fn empty_stop_attempt_budget(pool_keys: usize, max_retries: usize) -> usize {
    // Contract `2026-10-07-empty-stop-budget-contract` C2 (formula per Lead
    // ruling, (5,0)->10): the pre-commit budget scales with the key pool —
    // two in-place tries per key before rotation — but is floored at
    // `MIN_EMPTY_STOP_ATTEMPTS` (>= small pools / zero-key edge) and hard-capped
    // at `MAX_EMPTY_STOP_ATTEMPTS_CAP` so a pool-wide empty-STOP epidemic cannot
    // churn through `keys * per-key` unbounded attempts.
    std::cmp::max(max_retries, pool_keys.saturating_mul(2))
        .clamp(MIN_EMPTY_STOP_ATTEMPTS, MAX_EMPTY_STOP_ATTEMPTS_CAP)
}

/// Classify a collector error string as the upstream transient empty-STOP
/// anomaly. The marker substring is part of the contract asserted by tests
/// (`Antigravity stream completed with zero text and zero tool calls
/// (transient empty STOP)`), so routes can retry it transparently.
pub fn is_transient_empty_stop_error(msg: &str) -> bool {
    msg.contains("transient empty STOP")
}

/// Extract the `frames=N` trailer from a transient empty-STOP collector error
/// (R3). `None` when the marker is absent (legacy strings without the trailer
/// are treated as non-first-frame so the deterministic fast path never fires
/// on unparseable input).
pub fn empty_stop_frame_count(msg: &str) -> Option<u32> {
    let start = msg.find("[frames=")? + "[frames=".len();
    let rest = &msg[start..];
    let end = rest.find(']')?;
    rest[..end].parse::<u32>().ok()
}

/// Whether an upstream frame is "significant" for preamble frame accounting:
/// it either carries candidate content, a terminal finish reason, or a
/// deterministic block/error signal. Keepalive pings, usage-only frames and
/// role-only empty candidate frames are NOT significant and must not consume
/// the preamble frame budget (a burst of heartbeats during thinking warm-up
/// previously triggered `Ready` on a zero-content stream, committing the
/// response right before the late empty STOP arrived).
fn antigravity_frame_is_significant(val: &serde_json::Value) -> bool {
    let target = val.get("response").unwrap_or(val);
    if target
        .get("promptFeedback")
        .and_then(|f| f.get("blockReason"))
        .is_some()
    {
        return true;
    }
    if val.get("error").is_some() || target.get("error").is_some() {
        return true;
    }
    match target
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|c| c.first())
    {
        Some(first) => {
            if first.get("finishReason").is_some() {
                return true;
            }
            has_antigravity_content(val)
        }
        None => false,
    }
}

/// Bounded preamble verification for an Antigravity byte stream.
///
/// Inspects frames from the raw byte stream up to `max_frames` (16,
/// significant frames only) or until valid content (non-empty `text`,
/// including `thought` text, or `functionCall`) is confirmed. If an empty
/// candidate with `finishReason == "STOP"` is encountered before any content
/// has been emitted, returns `TransientEmptyStop` to allow transparent
/// gateway-side retry.
pub async fn verify_antigravity_stream_preamble<S, E>(
    stream: S,
    chunk_timeout: std::time::Duration,
) -> Result<AntigravityPreambleResult<S>, E>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    verify_antigravity_stream_preamble_with_deadline(
        stream,
        chunk_timeout,
        DEFAULT_PREAMBLE_DEADLINE,
    )
    .await
}

/// Like [`verify_antigravity_stream_preamble`], but with an explicit overall
/// wall-clock budget. When the budget lapses without content or terminal
/// signal, returns `Ready` with the buffered bytes (best-effort commit) so a
/// pathological upstream can never hold a request open indefinitely.
pub async fn verify_antigravity_stream_preamble_with_deadline<S, E>(
    stream: S,
    chunk_timeout: std::time::Duration,
    overall_deadline: std::time::Duration,
) -> Result<AntigravityPreambleResult<S>, E>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    let mut inner = stream;
    let mut buffered_bytes: Vec<Bytes> = Vec::new();
    let mut frame_buf = BytesMut::new();
    let mut frames_inspected = 0;
    // R1 attribution accumulators: warm-up signals seen in inspected
    // non-terminal frames before the terminal empty STOP arrived. Note:
    // non-empty thought *text* can never accumulate here — any frame carrying
    // it returns `Ready` via `has_antigravity_content` first. What CAN precede
    // the terminal STOP is signature-only trailers and usage-metadata frames.
    let mut skipped_warmup_frames: usize = 0;
    let mut saw_signature_before = false;
    let mut had_usage_before = false;
    let max_frames = 16;
    let max_buffered_bytes = 64 * 1024;
    let deadline = tokio::time::Instant::now() + overall_deadline;

    loop {
        // First check if any full SSE event exists in the frame_buf
        while let Some(len) = find_sse_boundary(&frame_buf) {
            let frame_block = frame_buf.split_to(len);
            let evt = parse_event_lines(&frame_block);
            let data = evt.data.trim();

            if !data.is_empty() && data != "[DONE]" {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                    // Check for safety filter block
                    if let Some(feedback) = val
                        .get("promptFeedback")
                        .or_else(|| val.get("response").and_then(|r| r.get("promptFeedback")))
                    {
                        if let Some(block_reason) =
                            feedback.get("blockReason").and_then(|b| b.as_str())
                        {
                            return Ok(AntigravityPreambleResult::DeterministicBlock {
                                reason: format!("safety block: {}", block_reason),
                            });
                        }
                    }

                    if has_antigravity_content(&val) {
                        return Ok(AntigravityPreambleResult::Ready {
                            buffered: buffered_bytes,
                            tail: inner,
                        });
                    }

                    if is_antigravity_empty_stop_frame(&val) {
                        // Attribute the terminal frame shape; `skipped_frames`
                        // counts warm-up frames seen before it (keepalives are
                        // not JSON and never reach this path, so this is the
                        // role-only / usage-only / signature-only count).
                        let mut shape = describe_antigravity_frame(&val);
                        shape.skipped_frames = skipped_warmup_frames;
                        shape.had_usage = shape.had_usage || had_usage_before;
                        shape.signature_only = shape.signature_only || saw_signature_before;
                        return Ok(AntigravityPreambleResult::TransientEmptyStop {
                            frames: frames_inspected,
                            shape,
                        });
                    }

                    // Only significant frames consume the frame budget.
                    if antigravity_frame_is_significant(&val) {
                        frames_inspected += 1;
                    } else {
                        // Non-significant but parsed JSON: warm-up
                        // (role-only / usage-only / signature-only trailer).
                        skipped_warmup_frames += 1;
                        let warm = describe_antigravity_frame(&val);
                        if warm.signature_only {
                            saw_signature_before = true;
                        }
                        if warm.had_usage {
                            had_usage_before = true;
                        }
                    }
                }
            } else if data == "[DONE]" {
                return Ok(AntigravityPreambleResult::TransientEmptyStop {
                    frames: frames_inspected,
                    shape: EmptyStopShape {
                        signature_only: saw_signature_before,
                        had_usage: had_usage_before,
                        skipped_frames: skipped_warmup_frames,
                        ..Default::default()
                    },
                });
            }

            if frames_inspected >= max_frames {
                return Ok(AntigravityPreambleResult::Ready {
                    buffered: buffered_bytes,
                    tail: inner,
                });
            }
        }

        if buffered_bytes.iter().map(|b| b.len()).sum::<usize>() >= max_buffered_bytes {
            return Ok(AntigravityPreambleResult::Ready {
                buffered: buffered_bytes,
                tail: inner,
            });
        }

        // Fetch next chunk from upstream, bounded by both the per-chunk stall
        // timeout and the overall preamble deadline.
        let now = tokio::time::Instant::now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            return Ok(AntigravityPreambleResult::Ready {
                buffered: buffered_bytes,
                tail: inner,
            });
        };
        let deadline_bounded = remaining < chunk_timeout;
        match tokio::time::timeout(remaining.min(chunk_timeout), inner.next()).await {
            Ok(Some(Ok(bytes))) => {
                frame_buf.extend_from_slice(&bytes);
                buffered_bytes.push(bytes);
            }
            Ok(Some(Err(e))) => {
                return Err(e);
            }
            Ok(None) => {
                // Stream ended at EOF before seeing any content
                return Ok(AntigravityPreambleResult::TransientEmptyStop {
                    frames: frames_inspected,
                    shape: EmptyStopShape {
                        signature_only: saw_signature_before,
                        had_usage: had_usage_before,
                        skipped_frames: skipped_warmup_frames,
                        ..Default::default()
                    },
                });
            }
            Err(_) => {
                if deadline_bounded {
                    // Overall preamble budget elapsed: commit what we have.
                    return Ok(AntigravityPreambleResult::Ready {
                        buffered: buffered_bytes,
                        tail: inner,
                    });
                }
                // Stalled chunk timeout
                return Ok(AntigravityPreambleResult::AbruptTermination);
            }
        }
    }
}

/// Translate an upstream **Antigravity** SSE byte stream into **OpenAI** SSE
/// frames (`data: {chunk}\n\n`, terminating with `data: [DONE]`). Used by
/// `/v1/chat/completions` when the routed upstream is Antigravity.
pub fn antigravity_sse_to_openai_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let response_id = format!("chatcmpl-{}", uuid_simple());
    let model = fallback_model.to_string();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();
    let has_emitted_chunks = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let has_emitted_chunks_flag = has_emitted_chunks.clone();
    let transport_errored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport_errored_flag = transport_errored.clone();

    let total_frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_frames_flag = total_frames.clone();
    let total_text_bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_text_bytes_flag = total_text_bytes.clone();
    let total_thought_bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_thought_bytes_flag = total_thought_bytes.clone();
    let total_tool_calls = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_tool_calls_flag = total_tool_calls.clone();
    let latest_finish_reason = std::sync::Arc::new(std::sync::RwLock::new(None::<String>));
    let latest_finish_reason_flag = latest_finish_reason.clone();
    let had_empty_stop_candidate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let had_empty_stop_candidate_flag = had_empty_stop_candidate.clone();

    let response_id_stream = response_id.clone();
    let model_stream = model.clone();

    tracing::debug!(
        model = %model,
        response_id = %response_id,
        "Initiating Antigravity SSE to OpenAI stream"
    );

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                    total_frames_flag.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                    // Upstream error or safety block inspection
                    if let Some(err_obj) = val.get("error").or_else(|| val.get("response").and_then(|r| r.get("error"))) {
                        let err_msg = err_obj.get("message").and_then(|m| m.as_str()).unwrap_or("unknown error");
                        let err_code = err_obj.get("code").map(|c| c.to_string()).unwrap_or_else(|| "none".to_string());
                        tracing::error!(
                            model = %model_stream,
                            response_id = %response_id_stream,
                            error_code = %err_code,
                            error_message = %err_msg,
                            "Antigravity upstream returned error frame during OpenAI SSE streaming"
                        );
                    }
                    if let Some(feedback) = val.get("promptFeedback").or_else(|| val.get("response").and_then(|r| r.get("promptFeedback"))) {
                        if let Some(block_reason) = feedback.get("blockReason").and_then(|b| b.as_str()) {
                            tracing::warn!(
                                model = %model_stream,
                                response_id = %response_id_stream,
                                block_reason = %block_reason,
                                "Antigravity prompt blocked by upstream safety/content filter"
                            );
                        }
                    }

                    if let Some(mut chunk) = antigravity_chunk_to_chat_chunk(&val, &model_stream, &response_id_stream) {
                        // Suppress raw empty STOP chunks when no content has ever been emitted.
                        // Upstream Google sometimes emits an initial frame with empty parts and finishReason STOP.
                        // Transmitting this chunk immediately signals a successful completion of zero length,
                        // triggering client EMPTY_RESPONSE assertions.
                        let is_empty_stop = chunk.choices.iter().all(|c| {
                            matches!(c.finish_reason, Some(ponyllm_protocol::openai::chat::FinishReason::Stop))
                                && c.delta.content.as_deref().unwrap_or("").is_empty()
                                && c.delta.reasoning_content.as_deref().unwrap_or("").is_empty()
                                && c.delta.tool_calls.is_none()
                        });

                        has_emitted_chunks_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        for ch in &chunk.choices {
                            if let Some(ref text) = ch.delta.content {
                                total_text_bytes_flag.fetch_add(text.len() as u64, std::sync::atomic::Ordering::Relaxed);
                            }
                            if let Some(ref reasoning) = ch.delta.reasoning_content {
                                total_thought_bytes_flag.fetch_add(reasoning.len() as u64, std::sync::atomic::Ordering::Relaxed);
                            }
                            if let Some(ref tc) = ch.delta.tool_calls {
                                total_tool_calls_flag.fetch_add(tc.len() as u64, std::sync::atomic::Ordering::Relaxed);
                            }
                        }

                        let had_tools = total_tool_calls_flag.load(std::sync::atomic::Ordering::Relaxed) > 0;
                        for ch in &mut chunk.choices {
                            // If this or any prior frame contained tool calls, sticky-override Stop to ToolCalls.
                            // Antigravity often outputs tool_calls in frame 1 without finishReason, then in frame 2
                            // emits empty parts with finishReason: "STOP". Downstream clients require finish_reason: "tool_calls".
                            if had_tools && matches!(ch.finish_reason, Some(ponyllm_protocol::openai::chat::FinishReason::Stop)) {
                                ch.finish_reason = Some(ponyllm_protocol::openai::chat::FinishReason::ToolCalls);
                            }
                            if let Some(ref fr) = ch.finish_reason {
                                let mut w = latest_finish_reason_flag.write().unwrap();
                                *w = Some(format!("{:?}", fr));
                            }
                        }

                        if chunk.choices.iter().any(|ch| ch.finish_reason.is_some()) {
                            tracing::debug!(
                                model = %model_stream,
                                response_id = %response_id_stream,
                                finish_reason = ?chunk.choices.first().and_then(|c| c.finish_reason.as_ref()),
                                "Antigravity SSE stream choice completed"
                            );
                            stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }

                        if is_empty_stop {
                            had_empty_stop_candidate_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }

                        if let Ok(json) = serde_json::to_string(&chunk) {
                            out.push(Ok(Bytes::from(format!("data: {}\n\n", json))));
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Antigravity SSE to OpenAI stream transport error encountered");
                transport_errored_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.push(Err(e));
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    // OpenAI streams must terminate with `data: [DONE]`.
    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            // If the stream did not stop normally and no transport error occurred,
            // synthesize the graceful Stop chunk only if at least one response chunk was emitted.
            // If the upstream ended abruptly with zero chunks emitted,
            // never synthesize a fake Stop chunk that masks the empty termination.
            if !stopped.load(std::sync::atomic::Ordering::SeqCst)
                && !transport_errored.load(std::sync::atomic::Ordering::SeqCst)
                && has_emitted_chunks.load(std::sync::atomic::Ordering::SeqCst)
            {
                let had_tools = total_tool_calls.load(std::sync::atomic::Ordering::Relaxed) > 0;
                let synth_finish = if had_tools {
                    ponyllm_protocol::openai::chat::FinishReason::ToolCalls
                } else {
                    ponyllm_protocol::openai::chat::FinishReason::Stop
                };
                let final_chunk = ChatCompletionChunk {
                    id: response_id.clone(),
                    object: "chat.completion.chunk".to_string(),
                    created: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    model: model.clone(),
                    choices: vec![ponyllm_protocol::openai::chat::ChatChunkChoice {
                        index: 0,
                        delta: ponyllm_protocol::openai::chat::ChatChunkDelta::default(),
                        finish_reason: Some(synth_finish),
                        logprobs: None,
                    }],
                    usage: None,
                    system_fingerprint: None,
                    service_tier: None,
                };
                if let Ok(json) = serde_json::to_string(&final_chunk) {
                    buf.extend_from_slice(format!("data: {}\n\n", json).as_bytes());
                }
            }

            let frames = total_frames.load(std::sync::atomic::Ordering::Relaxed);
            let text_bytes = total_text_bytes.load(std::sync::atomic::Ordering::Relaxed);
            let thought_bytes = total_thought_bytes.load(std::sync::atomic::Ordering::Relaxed);
            let tool_calls = total_tool_calls.load(std::sync::atomic::Ordering::Relaxed);
            let finish_reason = latest_finish_reason.read().unwrap().clone();

            // R4: thoughts-only (thought_bytes > 0, no visible text/tools) is a
            // successful reasoning-only completion, not an error — still 200.
            // Only the true zero (no text, no thought, no tools) warns.
            if text_bytes == 0 && tool_calls == 0 && !transport_errored.load(std::sync::atomic::Ordering::SeqCst) {
                if thought_bytes > 0 {
                    tracing::debug!(
                        model = %model,
                        response_id = %response_id,
                        total_frames = frames,
                        thought_bytes = thought_bytes,
                        finish_reason = ?finish_reason,
                        "Antigravity SSE to OpenAI stream finalized with reasoning-only content (no visible text)"
                    );
                } else {
                    tracing::warn!(
                        model = %model,
                        response_id = %response_id,
                        total_frames = frames,
                        thought_bytes = 0,
                        text_bytes = 0,
                        tool_calls = 0,
                        finish_reason = ?finish_reason,
                        "Antigravity SSE to OpenAI stream finalized with ZERO content bytes"
                    );
                }
            } else {
                tracing::debug!(
                    response_id = %response_id,
                    model = %model,
                    total_frames = frames,
                    text_bytes = text_bytes,
                    thought_bytes = thought_bytes,
                    tool_calls = tool_calls,
                    finish_reason = ?finish_reason,
                    "Antigravity SSE to OpenAI stream finalized with [DONE]"
                );
            }
            buf.extend_from_slice(b"data: [DONE]\n\n");
            Ok::<_, E>(Bytes::from(buf))
        }))
        .boxed()
}

/// Translate an upstream **Antigravity** SSE byte stream into **Anthropic** SSE
/// frames (`event: <type>\ndata: <json>\n\n`). Used by `/v1/messages` when
/// the routed upstream is Antigravity.
pub fn antigravity_sse_to_anthropic_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let fsm = std::sync::Arc::new(Mutex::new(ChatStreamToAnthropicFsm::new(fallback_model)));
    let fsm_flat = fsm.clone();
    let response_id = format!("chatcmpl-{}", uuid_simple());
    let model = fallback_model.to_string();
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();

    let total_frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_frames_flag = total_frames.clone();
    let total_content_events = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_content_events_flag = total_content_events.clone();
    let has_tool_calls = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let has_tool_calls_flag = has_tool_calls.clone();
    let transport_errored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport_errored_flag = transport_errored.clone();

    let response_id_stream = response_id.clone();
    let model_stream = model.clone();

    tracing::debug!(
        model = %model,
        response_id = %response_id,
        "Initiating Antigravity SSE to Anthropic stream"
    );

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                    total_frames_flag.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                    // Upstream error or safety block inspection
                    if let Some(err_obj) = val.get("error").or_else(|| val.get("response").and_then(|r| r.get("error"))) {
                        let err_msg = err_obj.get("message").and_then(|m| m.as_str()).unwrap_or("unknown error");
                        let err_code = err_obj.get("code").map(|c| c.to_string()).unwrap_or_else(|| "none".to_string());
                        tracing::error!(
                            model = %model_stream,
                            response_id = %response_id_stream,
                            error_code = %err_code,
                            error_message = %err_msg,
                            "Antigravity upstream returned error frame during Anthropic SSE streaming"
                        );
                    }
                    if let Some(feedback) = val.get("promptFeedback").or_else(|| val.get("response").and_then(|r| r.get("promptFeedback"))) {
                        if let Some(block_reason) = feedback.get("blockReason").and_then(|b| b.as_str()) {
                            tracing::warn!(
                                model = %model_stream,
                                response_id = %response_id_stream,
                                block_reason = %block_reason,
                                "Antigravity prompt blocked by upstream safety/content filter"
                            );
                        }
                    }

                    if let Some(mut chunk) = antigravity_chunk_to_chat_chunk(&val, &model_stream, &response_id_stream) {
                        if chunk.choices.iter().any(|c| c.delta.tool_calls.is_some()) {
                            has_tool_calls_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        let had_tools = has_tool_calls_flag.load(std::sync::atomic::Ordering::SeqCst);
                        for ch in &mut chunk.choices {
                            if had_tools && matches!(ch.finish_reason, Some(ponyllm_protocol::openai::chat::FinishReason::Stop)) {
                                ch.finish_reason = Some(ponyllm_protocol::openai::chat::FinishReason::ToolCalls);
                            }
                        }
                        if let Ok(events) = fsm_flat.lock().process_chunk(chunk) {
                            for e in events {
                                if matches!(
                                    e,
                                    MessageStreamEvent::ContentBlockDelta { .. }
                                        | MessageStreamEvent::ContentBlockStart { .. }
                                ) {
                                    total_content_events_flag.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                if matches!(e, MessageStreamEvent::MessageStop) {
                                    tracing::debug!(
                                        model = %model_stream,
                                        response_id = %response_id_stream,
                                        "Antigravity SSE to Anthropic stream reached MessageStop"
                                    );
                                    stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                                if let Some(b) = anthropic_event_to_sse_bytes(&e) {
                                    out.push(Ok(b));
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Antigravity SSE to Anthropic stream transport error encountered");
                transport_errored_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.push(Err(e));
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    // At stream end, guarantee the Anthropic conversation terminates unless a
    // transport error already ended it with failure.
    let term_response_id = response_id.clone();
    let term_model = fallback_model.to_string();
    translated
        .chain(futures_util::stream::once(async move {
            let synthetic = if !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                match fsm.lock().finish_if_open() {
                    Some(events) => {
                        let mut buf = Vec::new();
                        for e in &events {
                            if let Some(b) = anthropic_event_to_sse_bytes(e) {
                                buf.extend_from_slice(&b);
                            }
                        }
                        Bytes::from(buf)
                    }
                    None => Bytes::new(),
                }
            } else {
                Bytes::new()
            };

            let frames = total_frames.load(std::sync::atomic::Ordering::Relaxed);
            let content_events = total_content_events.load(std::sync::atomic::Ordering::Relaxed);

            if content_events == 0 && !transport_errored.load(std::sync::atomic::Ordering::SeqCst) {
                tracing::warn!(
                    response_id = %term_response_id,
                    model = %term_model,
                    total_frames = frames,
                    content_events = 0,
                    "Antigravity SSE to Anthropic stream finalized with ZERO content events! Emitting stream error event to guide client retry."
                );
                let err_event = MessageStreamEvent::Error {
                    error: ponyllm_protocol::anthropic::AnthropicErrorDetail {
                        r#type: "api_error".to_string(),
                        message: format!("model \"{}\" returned a completed response with no content (upstream transient empty STOP)", term_model),
                    },
                };
                let mut buf = Vec::new();
                if let Some(b) = anthropic_event_to_sse_bytes(&err_event) {
                    buf.extend_from_slice(&b);
                }
                Ok::<_, E>(Bytes::from(buf))
            } else {
                tracing::debug!(
                    response_id = %term_response_id,
                    model = %term_model,
                    total_frames = frames,
                    content_events = content_events,
                    "Antigravity SSE to Anthropic stream finalized"
                );
                Ok::<_, E>(synthetic)
            }
        }))
        .boxed()
}

/// Translate an upstream **Gemini** (`generativelanguage.googleapis.com`)
/// SSE byte stream into **OpenAI** SSE frames (`data: {chunk}\n\n`,
/// terminating with `data: [DONE]`).
///
/// Used by all three downstream routes when the routed upstream speaks the
/// native Gemini API: the route layer then projects these OpenAI chat chunks
/// onto Anthropic Messages (`openai_sse_to_anthropic_stream`) or Responses
/// (`chat_sse_to_responses_stream`).
///
/// Unlike the Antigravity translator this stream has no `response` envelope,
/// no frame-level `promptFeedback` gating contract and no empty-STOP preamble
/// semantics: every parsed frame is mapped straight through
/// `gemini_chunk_to_chat_chunk`. A truncated upstream (EOF without a
/// `finishReason`) is still closed with one synthesized terminal chunk so a
/// downstream client never hangs waiting for `finish_reason`.
pub fn gemini_sse_to_openai_stream<S, E>(
    stream: S,
    fallback_model: &str,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let model = fallback_model.to_string();
    // Gemini repeats `responseId` on every frame but a truncated stream may
    // never carry one: the first parsed frame fixes the downstream id (derived
    // from `responseId` when present) so chunk ids never change mid-stream.
    let response_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let response_id_stream = response_id.clone();
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = stopped.clone();
    let transport_errored = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport_errored_flag = transport_errored.clone();
    let has_emitted_chunks = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let has_emitted_chunks_flag = has_emitted_chunks.clone();
    let total_frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_frames_flag = total_frames.clone();
    let total_text_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_text_bytes_flag = total_text_bytes.clone();
    let total_thought_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_thought_bytes_flag = total_thought_bytes.clone();
    let total_tool_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_tool_calls_flag = total_tool_calls.clone();
    let last_usage: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let last_usage_flag = last_usage.clone();
    let latest_finish_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let latest_finish_reason_flag = latest_finish_reason.clone();

    let model_stream = model.clone();

    tracing::debug!(
        model = %model,
        "Initiating Gemini SSE to OpenAI stream"
    );

    let translated = sse_event_stream(stream).flat_map(move |res| {
        let mut out: Vec<Result<Bytes, E>> = Vec::new();
        match res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    // terminal / heartbeat frame: nothing to forward
                } else {
                    match serde_json::from_str::<serde_json::Value>(data) {
                        Ok(val) => {
                            total_frames_flag.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                            // A frame-level `error` object is *not* success: log it
                            // loudly and keep the stream structurally valid (the EOF
                            // tail terminates it) instead of silently swallowing it.
                            if let Some(err_obj) = val.get("error") {
                                tracing::error!(
                                    model = %model_stream,
                                    error_code = %err_obj
                                        .get("code")
                                        .map(|c| c.to_string())
                                        .unwrap_or_else(|| "none".to_string()),
                                    error_message = %err_obj
                                        .get("message")
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("unknown error"),
                                    "Gemini upstream returned an error frame during OpenAI SSE streaming"
                                );
                            }
                            // Native shape has no envelope; tolerate one defensively.
                            if let Some(block_reason) = val
                                .get("promptFeedback")
                                .or_else(|| {
                                    val.get("response").and_then(|r| r.get("promptFeedback"))
                                })
                                .and_then(|f| f.get("blockReason"))
                                .and_then(|b| b.as_str())
                            {
                                tracing::warn!(
                                    model = %model_stream,
                                    block_reason = %block_reason,
                                    "Gemini prompt blocked by upstream safety/content filter"
                                );
                            }
                            // Keep the freshest token accounting for the terminal
                            // chunk: Gemini emits it on the last content frame, or on
                            // a trailing usage-only frame.
                            if let Some(usage) = val
                                .get("usageMetadata")
                                .or_else(|| {
                                    val.get("response").and_then(|r| r.get("usageMetadata"))
                                })
                            {
                                *last_usage_flag.lock() = Some(usage.clone());
                            }

                            let chunk_id = {
                                let mut guard = response_id_stream.lock();
                                guard
                                    .get_or_insert_with(|| {
                                        gemini_chat_id(
                                            val.get("responseId").and_then(|id| id.as_str()),
                                        )
                                    })
                                    .clone()
                            };

                            if let Some(mut chunk) =
                                gemini_chunk_to_chat_chunk(&val, &model_stream, &chunk_id)
                            {
                                has_emitted_chunks_flag
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                for ch in &chunk.choices {
                                    if let Some(text) = ch.delta.content.as_deref() {
                                        total_text_bytes_flag.fetch_add(
                                            text.len() as u64,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                    if let Some(reasoning) = ch.delta.reasoning_content.as_deref()
                                    {
                                        total_thought_bytes_flag.fetch_add(
                                            reasoning.len() as u64,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                    if let Some(tc) = ch.delta.tool_calls.as_ref() {
                                        total_tool_calls_flag.fetch_add(
                                            tc.len() as u64,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                }

                                // Cross-frame tool-call state (E2E regression,
                                // gemini-3.6-flash via /v1/chat/completions):
                                // native Gemini emits the `functionCall` part and
                                // the `finishReason: STOP` terminator in *separate*
                                // frames. The translator maps one frame at a time,
                                // so the STOP frame — which carries no tool_calls —
                                // would otherwise surface as `finish_reason: stop`
                                // and downstream clients (most visibly Anthropic's
                                // FSM, `stop_reason: tool_use`) would end a tool
                                // round-trip as an ordinary text completion.
                                // Sticky promotion: once any tool call has been
                                // seen, a plain Stop finish is rewritten to
                                // ToolCalls. Non-Stop reasons (Length, …) are left
                                // untouched — truncation is not a tool completion.
                                let had_tools =
                                    total_tool_calls_flag.load(std::sync::atomic::Ordering::Relaxed)
                                        > 0;
                                for ch in &mut chunk.choices {
                                    if had_tools
                                        && matches!(
                                            ch.finish_reason,
                                            Some(ponyllm_protocol::openai::chat::FinishReason::Stop)
                                        )
                                    {
                                        tracing::debug!(
                                            model = %model_stream,
                                            response_id = %chunk_id,
                                            "Gemini STOP frame follows tool calls; promoting finish_reason Stop -> ToolCalls"
                                        );
                                        ch.finish_reason =
                                            Some(ponyllm_protocol::openai::chat::FinishReason::ToolCalls);
                                    }
                                    if let Some(ref fr) = ch.finish_reason {
                                        *latest_finish_reason_flag.lock() =
                                            Some(format!("{:?}", fr));
                                    }
                                }
                                if chunk.choices.iter().any(|c| c.finish_reason.is_some()) {
                                    tracing::debug!(
                                        model = %model_stream,
                                        response_id = %chunk_id,
                                        finish_reason = ?chunk.choices.first().and_then(|c| c.finish_reason.as_ref()),
                                        "Gemini SSE stream choice completed"
                                    );
                                    stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                }

                                if let Ok(json) = serde_json::to_string(&chunk) {
                                    out.push(Ok(Bytes::from(format!("data: {}\n\n", json))));
                                }
                            }
                        }
                        Err(e) => {
                            // Never panic and never fabricate content from a frame
                            // the gateway could not read.
                            tracing::warn!(
                                model = %model_stream,
                                error = %e,
                                "Gemini upstream SSE frame is not valid JSON; skipping frame"
                            );
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Gemini SSE to OpenAI stream transport error encountered");
                transport_errored_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                stopped_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.push(Err(e));
            }
        }
        let iter = futures_util::stream::iter(out);
        futures_util::stream::BoxStream::from(Box::pin(iter)
            as std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, E>> + Send>>)
    });

    // OpenAI streams must terminate with `data: [DONE]`, and an upstream that
    // ended without `finishReason` must still hand the client a terminal chunk.
    translated
        .chain(futures_util::stream::once(async move {
            let mut buf = Vec::new();
            if !stopped.load(std::sync::atomic::Ordering::SeqCst)
                && !transport_errored.load(std::sync::atomic::Ordering::SeqCst)
            {
                let id = {
                    let mut guard = response_id.lock();
                    guard.get_or_insert_with(|| gemini_chat_id(None)).clone()
                };
                let finish = if total_tool_calls.load(std::sync::atomic::Ordering::Relaxed) > 0 {
                    ponyllm_protocol::openai::chat::FinishReason::ToolCalls
                } else {
                    ponyllm_protocol::openai::chat::FinishReason::Stop
                };
                let usage = last_usage.lock().clone();
                let final_chunk = gemini_terminal_chunk(&model, &id, usage, finish);
                if let Ok(json) = serde_json::to_string(&final_chunk) {
                    buf.extend_from_slice(format!("data: {}\n\n", json).as_bytes());
                }
            }

            let frames = total_frames.load(std::sync::atomic::Ordering::Relaxed);
            let text_bytes = total_text_bytes.load(std::sync::atomic::Ordering::Relaxed);
            let thought_bytes = total_thought_bytes.load(std::sync::atomic::Ordering::Relaxed);
            let tool_calls = total_tool_calls.load(std::sync::atomic::Ordering::Relaxed);
            let finish_reason = latest_finish_reason.lock().clone();
            let emitted = has_emitted_chunks.load(std::sync::atomic::Ordering::SeqCst);

            if text_bytes == 0
                && tool_calls == 0
                && !transport_errored.load(std::sync::atomic::Ordering::SeqCst)
            {
                if thought_bytes > 0 {
                    tracing::debug!(
                        model = %model,
                        total_frames = frames,
                        thought_bytes = thought_bytes,
                        finish_reason = ?finish_reason,
                        "Gemini SSE to OpenAI stream finalized with reasoning-only content (no visible text)"
                    );
                } else {
                    tracing::warn!(
                        model = %model,
                        total_frames = frames,
                        emitted_chunks = emitted,
                        finish_reason = ?finish_reason,
                        "Gemini SSE to OpenAI stream finalized with ZERO content bytes"
                    );
                }
            } else {
                tracing::debug!(
                    model = %model,
                    total_frames = frames,
                    text_bytes = text_bytes,
                    thought_bytes = thought_bytes,
                    tool_calls = tool_calls,
                    finish_reason = ?finish_reason,
                    "Gemini SSE to OpenAI stream finalized with [DONE]"
                );
            }

            buf.extend_from_slice(b"data: [DONE]\n\n");
            Ok::<_, E>(Bytes::from(buf))
        }))
        .boxed()
}

/// Collect upstream Antigravity SSE stream into a consolidated Gemini response Value.
pub async fn collect_antigravity_sse_to_json<S, E>(stream: S) -> Result<serde_json::Value, String>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    collect_antigravity_sse_to_json_with_timeout(stream, std::time::Duration::from_secs(15)).await
}

/// Collect an upstream OpenAI chat-completions SSE stream into one
/// consolidated `chat.completion` JSON body.
///
/// Used for OpenCode zen free models: the Console free-tier gate rejects
/// non-stream upstream bodies (`FreeTierError`) even when the tool gate is
/// satisfied, so a non-stream downstream request must be executed as an
/// upstream stream and aggregated here. Mirrors the Antigravity collector
/// contract: error frames and empty streams yield `Err` so route-level
/// failover still applies.
pub async fn collect_chat_sse_to_json<S, E>(stream: S) -> Result<serde_json::Value, String>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    collect_chat_sse_to_json_with_timeout(stream, std::time::Duration::from_secs(30)).await
}

pub async fn collect_chat_sse_to_json_with_timeout<S, E>(
    stream: S,
    chunk_timeout: std::time::Duration,
) -> Result<serde_json::Value, String>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    #[derive(Default)]
    struct ToolAcc {
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    }
    #[derive(Default)]
    struct ChoiceAcc {
        role: Option<String>,
        content: String,
        reasoning: String,
        tool_calls: std::collections::BTreeMap<u64, ToolAcc>,
        finish_reason: Option<String>,
    }

    let mut sse_stream = Box::pin(sse_event_stream(stream));
    let mut choices: std::collections::BTreeMap<u64, ChoiceAcc> = std::collections::BTreeMap::new();
    let mut id: Option<String> = None;
    let mut model: Option<String> = None;
    let mut created: Option<i64> = None;
    let mut usage: Option<serde_json::Value> = None;
    let mut saw_frame = false;

    loop {
        let evt = match tokio::time::timeout(chunk_timeout, sse_stream.next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                return Err(format!(
                    "Chat SSE stream stalled: {:?} chunk timeout exceeded",
                    chunk_timeout
                ))
            }
        };
        let evt = match evt {
            Ok(e) => e,
            Err(e) => return Err(format!("Chat SSE transport error: {}", e)),
        };
        let data = evt.data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        if let Some(err_obj) = val.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("chat upstream error frame");
            return Err(format!("Chat stream error frame: {}", msg));
        }
        saw_frame = true;
        if id.is_none() {
            id = val.get("id").and_then(|v| v.as_str()).map(String::from);
        }
        if model.is_none() {
            model = val.get("model").and_then(|v| v.as_str()).map(String::from);
        }
        if created.is_none() {
            created = val.get("created").and_then(|v| v.as_i64());
        }
        if val.get("usage").map(|u| !u.is_null()).unwrap_or(false) {
            usage = Some(val.get("usage").cloned().unwrap_or(serde_json::Value::Null));
        }
        let Some(chunk_choices) = val.get("choices").and_then(|v| v.as_array()) else {
            continue;
        };
        for ch in chunk_choices {
            let idx = ch.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            let acc = choices.entry(idx).or_default();
            if let Some(delta) = ch.get("delta") {
                if acc.role.is_none() {
                    acc.role = delta.get("role").and_then(|v| v.as_str()).map(String::from);
                }
                if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
                    acc.content.push_str(c);
                }
                // zen chat deltas carry `reasoning`; deepseek-style uses
                // `reasoning_content` — fold both into the latter.
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(r) = delta.get(key).and_then(|v| v.as_str()) {
                        acc.reasoning.push_str(r);
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tcs {
                        let tidx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                        let tool = acc.tool_calls.entry(tidx).or_default();
                        if tool.id.is_none() {
                            tool.id = tc.get("id").and_then(|v| v.as_str()).map(String::from);
                        }
                        if let Some(f) = tc.get("function") {
                            if tool.name.is_none() {
                                tool.name =
                                    f.get("name").and_then(|v| v.as_str()).map(String::from);
                            }
                            if let Some(a) = f.get("arguments").and_then(|v| v.as_str()) {
                                tool.arguments.push_str(a);
                            }
                        }
                    }
                }
            }
            if let Some(fr) = ch.get("finish_reason").and_then(|v| v.as_str()) {
                acc.finish_reason = Some(fr.to_string());
            }
        }
    }

    if !saw_frame || choices.is_empty() {
        return Err("Chat SSE stream ended without choices".to_string());
    }

    let built_choices: Vec<serde_json::Value> = choices
        .into_iter()
        .map(|(idx, acc)| {
            let mut message = serde_json::Map::new();
            message.insert("role".into(), serde_json::Value::String(acc.role.unwrap_or_else(|| "assistant".into())));
            let has_tools = !acc.tool_calls.is_empty();
            if acc.content.is_empty() && has_tools {
                message.insert("content".into(), serde_json::Value::Null);
            } else {
                message.insert("content".into(), serde_json::Value::String(acc.content.clone()));
            }
            if !acc.reasoning.is_empty() {
                message.insert("reasoning_content".into(), serde_json::Value::String(acc.reasoning.clone()));
            }
            if has_tools {
                let tools: Vec<serde_json::Value> = acc
                    .tool_calls
                    .into_iter()
                    .map(|(tidx, t)| {
                        serde_json::json!({
                            "index": tidx,
                            "id": t.id.unwrap_or_else(|| format!("call_{}", tidx)),
                            "type": "function",
                            "function": {"name": t.name.unwrap_or_default(), "arguments": t.arguments}
                        })
                    })
                    .collect();
                message.insert("tool_calls".into(), serde_json::Value::Array(tools));
            }
            serde_json::json!({
                "index": idx,
                "message": message,
                "finish_reason": acc.finish_reason.unwrap_or_else(|| "stop".into()),
            })
        })
        .collect();

    let mut out = serde_json::Map::new();
    out.insert(
        "id".into(),
        serde_json::Value::String(id.unwrap_or_else(|| "chatcmpl-ponyllm".into())),
    );
    out.insert(
        "object".into(),
        serde_json::Value::String("chat.completion".into()),
    );
    out.insert(
        "created".into(),
        serde_json::Value::Number(created.unwrap_or_default().into()),
    );
    out.insert(
        "model".into(),
        serde_json::Value::String(model.unwrap_or_default()),
    );
    out.insert("choices".into(), serde_json::Value::Array(built_choices));
    if let Some(u) = usage {
        out.insert("usage".into(), u);
    } else {
        out.insert(
            "usage".into(),
            serde_json::json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}),
        );
    }
    Ok(serde_json::Value::Object(out))
}

/// Collect an upstream OpenAI Responses SSE stream into the consolidated
/// `response` JSON object. The terminal `response.completed` event carries
/// the full response object, so aggregation is a scan for that event;
/// `response.failed`/`error` events surface as `Err` for route failover.
pub async fn collect_responses_sse_to_json<S, E>(stream: S) -> Result<serde_json::Value, String>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    collect_responses_sse_to_json_with_timeout(stream, std::time::Duration::from_secs(30)).await
}

pub async fn collect_responses_sse_to_json_with_timeout<S, E>(
    stream: S,
    chunk_timeout: std::time::Duration,
) -> Result<serde_json::Value, String>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let mut sse_stream = Box::pin(sse_event_stream(stream));
    loop {
        let evt = match tokio::time::timeout(chunk_timeout, sse_stream.next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                return Err(format!(
                    "Responses SSE stream stalled: {:?} chunk timeout exceeded",
                    chunk_timeout
                ))
            }
        };
        let evt = match evt {
            Ok(e) => e,
            Err(e) => return Err(format!("Responses SSE transport error: {}", e)),
        };
        let data = evt.data.trim();
        if data.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match ev_type {
            "response.completed" => {
                if let Some(resp) = val.get("response") {
                    return Ok(resp.clone());
                }
            }
            "response.failed" | "error" => {
                let err = val
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .unwrap_or(&val);
                let msg = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .or_else(|| err.get("code").and_then(|c| c.as_str()))
                    .unwrap_or("responses upstream error event");
                return Err(format!("Responses stream error event: {}", msg));
            }
            _ => {}
        }
    }
    Err("Responses SSE stream ended without response.completed".to_string())
}

/// Collect upstream Antigravity SSE stream into a consolidated Gemini response Value with configurable chunk timeout.
pub async fn collect_antigravity_sse_to_json_with_timeout<S, E>(
    stream: S,
    chunk_timeout: std::time::Duration,
) -> Result<serde_json::Value, String>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let mut sse_stream = Box::pin(sse_event_stream(stream));
    let mut collected_parts: Vec<serde_json::Value> = Vec::new();
    let mut finish_reason = None;
    let mut usage_metadata = serde_json::json!({
        "promptTokenCount": 0,
        "candidatesTokenCount": 0,
        "totalTokenCount": 0
    });
    let mut has_data = false;
    let mut frame_count: u32 = 0;
    let mut total_thought_bytes: usize = 0;
    let mut total_text_bytes: usize = 0;
    let mut function_call_count: usize = 0;

    loop {
        let chunk_res = match tokio::time::timeout(chunk_timeout, sse_stream.next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                return Err(format!(
                    "Antigravity SSE stream stalled: {:?} chunk timeout exceeded",
                    chunk_timeout
                ))
            }
        };

        match chunk_res {
            Ok(evt) => {
                let data = evt.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(data) {
                    if let Some(err_obj) = val
                        .get("error")
                        .or_else(|| val.get("response").and_then(|r| r.get("error")))
                    {
                        let msg = err_obj
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("Antigravity upstream error frame");
                        tracing::error!(frame = frame_count + 1, error = %msg, "Antigravity upstream returned error frame");
                        return Err(format!("Antigravity stream error frame: {}", msg));
                    }
                    has_data = true;
                    frame_count += 1;
                    let target = val.get("response").unwrap_or(&val);
                    if let Some(candidates) = target.get("candidates").and_then(|v| v.as_array()) {
                        if let Some(cand) = candidates.first() {
                            if let Some(fr) = cand.get("finishReason").and_then(|f| f.as_str()) {
                                finish_reason = Some(fr.to_string());
                                tracing::debug!(frame = frame_count, finish_reason = %fr, "Antigravity SSE frame carries finishReason");
                            }
                            if let Some(parts) = cand
                                .get("content")
                                .and_then(|c| c.get("parts"))
                                .and_then(|p| p.as_array())
                            {
                                for part in parts {
                                    // R1: candidate parts are per-frame noise
                                    // (a bare thoughtSignature trailer is ~2KB);
                                    // log at debug with the signature redacted.
                                    tracing::debug!(
                                        "Antigravity candidate part: {:?}",
                                        redact_part_for_log(part)
                                    );
                                    let is_thought = part
                                        .get("thought")
                                        .and_then(|t| t.as_bool())
                                        .unwrap_or(false);
                                    if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                                        if is_thought {
                                            total_thought_bytes += txt.len();
                                        } else {
                                            total_text_bytes += txt.len();
                                        }
                                    }
                                    if part.get("functionCall").is_some() {
                                        function_call_count += 1;
                                    }
                                    if let (Some(last), Some(new_text)) = (
                                        collected_parts.last_mut(),
                                        part.get("text").and_then(|t| t.as_str()),
                                    ) {
                                        let last_thought = last
                                            .get("thought")
                                            .and_then(|t| t.as_bool())
                                            .unwrap_or(false);
                                        let new_thought = part
                                            .get("thought")
                                            .and_then(|t| t.as_bool())
                                            .unwrap_or(false);
                                        if last.get("text").is_some() && last_thought == new_thought
                                        {
                                            if let Some(old_text) = last.get_mut("text") {
                                                if let Some(s) = old_text.as_str() {
                                                    *old_text = serde_json::Value::String(format!(
                                                        "{}{}",
                                                        s, new_text
                                                    ));
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                    collected_parts.push(part.clone());
                                }
                            }
                        }
                    }
                    if let Some(usage) = target.get("usageMetadata") {
                        usage_metadata = usage.clone();
                    }
                    tracing::trace!(
                        frame = frame_count,
                        parts_in_frame = target
                            .get("candidates")
                            .and_then(|c| c.as_array())
                            .and_then(|c| c.first())
                            .and_then(|f| f.get("content"))
                            .and_then(|c| c.get("parts"))
                            .and_then(|p| p.as_array())
                            .map(|p| p.len())
                            .unwrap_or(0),
                        "Processed Antigravity SSE frame"
                    );
                }
            }
            Err(e) => {
                return Err(format!("SSE stream error while collecting: {}", e));
            }
        }
    }

    if !has_data && collected_parts.is_empty() {
        return Err("No data collected from Antigravity SSE stream".to_string());
    }

    let final_finish_reason = finish_reason.unwrap_or_else(|| "STOP".to_string());

    // R4: thoughts-only is a SUCCESS carrying reasoning (unified with the
    // stream preamble, which treats non-empty thought text as content).
    // Only a zero-text AND zero-thought STOP is an empty completion.
    // The terminal error string carries `frames=N` so the route-level R3
    // detector can tell first-frame determinism from a late empty STOP
    // without re-parsing the stream.
    if total_text_bytes == 0 && function_call_count == 0 && total_thought_bytes == 0 {
        tracing::warn!(
            total_frames = frame_count,
            total_thought_bytes = 0,
            total_text_bytes = 0,
            function_call_count,
            finish_reason = %final_finish_reason,
            usage = ?usage_metadata,
            "Antigravity SSE stream completed with ZERO content bytes! (Model produced no text, no thoughts, hit max_tokens/safety stop)"
        );
        // Transparent Gateway Retry: If upstream terminated with STOP but produced zero
        // text and zero tool calls, this is a transient upstream anomaly (empty completion).
        // Returning an error here triggers the gateway's automatic failover/retry loop,
        // preventing downstream clients (Claude Code, Codex, pi-ai) from receiving an empty completion.
        if final_finish_reason == "STOP" {
            return Err(format!("Antigravity stream completed with zero text and zero tool calls (transient empty STOP) [frames={}]", frame_count));
        }
    } else {
        tracing::debug!(
            total_frames = frame_count,
            total_thought_bytes,
            total_text_bytes,
            function_call_count,
            finish_reason = %final_finish_reason,
            usage = ?usage_metadata,
            "Antigravity SSE stream collection finished successfully"
        );
    }

    Ok(serde_json::json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": collected_parts
            },
            "finishReason": final_finish_reason
        }],
        "usageMetadata": usage_metadata
    }))
}

/// Context for single-append stream telemetry.
///
/// Streaming routes emit a `StreamStarted` event when the upstream connection
/// is established. Completion, mid-stream failures and client cancels are
/// appended with the same `request_id`; metrics and frames derive from them.
#[derive(Debug, Clone)]
pub struct StreamFailureContext {
    pub bus: Arc<EventBus>,
    pub ctx: EventCtx,
    pub provider: String,
    pub stages: Arc<Mutex<StageTimings>>,
    pub request_snippet: Option<String>,
    pub estimated_prompt_tokens: u64,
    pub attempt_start: Option<Instant>,
    pub key_pool: Option<Arc<ponyllm_core::pool::KeyPool>>,
    pub key_id: Option<String>,
    pub sentry: Option<Arc<ponyllm_core::sentry::SentryClient>>,
}

/// Telemetry wrapper stream tracking TTFT on first emitted chunk and measuring TPS on completion.
/// Optional RAII budget & upstream spend settlement hook attached to a
/// [`TelemetryStream`]. Settles reservations and records upstream spend when
/// the stream completes or is cancelled after emitting chunks; releases
/// reservations cleanly on zero-chunk errors or early drops.
pub struct StreamBudgetSettlement {
    pub primary_reservation: Option<ponyllm_core::BudgetReservation>,
    pub concrete_reservation: Option<ponyllm_core::BudgetReservation>,
    pub budget_tracker: Arc<ponyllm_core::BudgetTracker>,
    pub provider_name: String,
    pub upstream_key_id: Option<String>,
    pub pricing: ponyllm_core::pool::PricingConfig,
    pub provider_spend_caps: Vec<ponyllm_core::SpendCapConfig>,
    pub key_spend_caps: Vec<ponyllm_core::SpendCapConfig>,
}

impl StreamBudgetSettlement {
    pub fn from_state(
        state: &Arc<crate::state::AppState>,
        provider_name: &str,
        model_id: &str,
        upstream_key_id: Option<String>,
        primary_reservation: Option<ponyllm_core::BudgetReservation>,
        concrete_reservation: Option<ponyllm_core::BudgetReservation>,
    ) -> Self {
        let (pricing, provider_spend_caps, key_spend_caps) = {
            let cfg = state.config.read();
            match cfg.providers.get(provider_name) {
                Some(p) => {
                    let k_caps = upstream_key_id
                        .as_deref()
                        .and_then(|kid| p.key_spend_caps.get(kid))
                        .cloned()
                        .unwrap_or_default();
                    (p.get_model_pricing(model_id), p.spend_caps.clone(), k_caps)
                }
                None => (
                    ponyllm_core::pool::PricingConfig::default(),
                    Vec::new(),
                    Vec::new(),
                ),
            }
        };
        Self {
            primary_reservation,
            concrete_reservation,
            budget_tracker: state.budget_tracker.clone(),
            provider_name: provider_name.to_string(),
            upstream_key_id,
            pricing,
            provider_spend_caps,
            key_spend_caps,
        }
    }

    fn settle(
        mut self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
    ) {
        let total_tokens = prompt_tokens.saturating_add(completion_tokens);
        let cost_usd = self
            .pricing
            .calculate_cost(prompt_tokens, cached_tokens, completion_tokens);
        if let Some(res) = self.primary_reservation.take() {
            res.settle(total_tokens, cost_usd);
        }
        if let Some(res) = self.concrete_reservation.take() {
            res.settle(total_tokens, cost_usd);
        }
        if cost_usd.is_finite() && cost_usd > 0.0 {
            let now = ponyllm_core::now_unix_secs();
            if !self.provider_spend_caps.is_empty() {
                let entity =
                    crate::routes::gate::spend_cap_provider_entity(&self.provider_name);
                self.budget_tracker.record_spend(
                    &entity,
                    &self.provider_spend_caps,
                    cost_usd,
                    now,
                );
            }
            if let Some(kid) = self.upstream_key_id.as_deref() {
                if !self.key_spend_caps.is_empty() {
                    let entity =
                        crate::routes::gate::spend_cap_key_entity(&self.provider_name, kid);
                    self.budget_tracker
                        .record_spend(&entity, &self.key_spend_caps, cost_usd, now);
                }
            }
        }
    }

    fn cancel(mut self) {
        if let Some(res) = self.primary_reservation.take() {
            res.cancel();
        }
        if let Some(res) = self.concrete_reservation.take() {
            res.cancel();
        }
    }
}

pub struct TelemetryStream<S> {
    inner: S,
    failure_ctx: StreamFailureContext,
    budget_settlement: Option<StreamBudgetSettlement>,
    first_token_time: Option<Instant>,
    last_chunk_time: Option<Instant>,
    gaps_ms: Vec<f64>,
    max_gap_ms: f64,
    stall_count: u64,
    chunks_emitted: u64,
    bytes_emitted: u64,
    content_chars_emitted: u64,
    usage_completion_tokens: Option<u64>,
    usage_prompt_tokens: Option<u64>,
    usage_cached_tokens: Option<u64>,
    collected_text: String,
    has_error: bool,
    completed: bool,
    last_error: Option<String>,
}

const STALL_GAP_MS: f64 = 1000.0;
/// Emit a `StreamProgress` event every N chunks: O(1) amortized observability
/// for long streams without per-chunk log volume.
const PROGRESS_EVERY: u64 = 64;

impl<S> TelemetryStream<S> {
    pub fn new(inner: S, failure_ctx: StreamFailureContext) -> Self {
        Self {
            inner,
            failure_ctx,
            budget_settlement: None,
            first_token_time: None,
            last_chunk_time: None,
            gaps_ms: Vec::new(),
            max_gap_ms: 0.0,
            stall_count: 0,
            chunks_emitted: 0,
            bytes_emitted: 0,
            content_chars_emitted: 0,
            usage_completion_tokens: None,
            usage_prompt_tokens: None,
            usage_cached_tokens: None,
            collected_text: String::new(),
            has_error: false,
            completed: false,
            last_error: None,
        }
    }

    pub fn with_budget_settlement(mut self, hook: Option<StreamBudgetSettlement>) -> Self {
        self.budget_settlement = hook;
        self
    }

    fn observe_chunk(&mut self, item_bytes: &[u8]) {
        let now = Instant::now();
        if let Some(last) = self.last_chunk_time {
            let gap = now.saturating_duration_since(last).as_secs_f64() * 1000.0;
            self.gaps_ms.push(gap);
            if gap > self.max_gap_ms {
                self.max_gap_ms = gap;
            }
            if gap >= STALL_GAP_MS {
                self.stall_count += 1;
            }
        } else {
            self.first_token_time = Some(now);
        }
        self.last_chunk_time = Some(now);
        self.chunks_emitted += 1;
        self.bytes_emitted += item_bytes.len() as u64;

        // Inspect SSE payload to extract real content characters and usage output_tokens
        let (chars, usage_comp, usage_prompt, usage_cached, text_delta) =
            estimate_tokens_from_sse_bytes(item_bytes);
        self.content_chars_emitted += chars as u64;
        if !text_delta.is_empty() && self.collected_text.len() < 10 * 1024 * 1024 {
            self.collected_text.push_str(&text_delta);
        }
        if let Some(toks) = usage_comp {
            self.usage_completion_tokens = Some(toks);
        }
        if let Some(toks) = usage_prompt {
            self.usage_prompt_tokens = Some(toks);
        }
        if let Some(toks) = usage_cached {
            self.usage_cached_tokens = Some(toks);
        }
    }

    fn build_flow(&self, now: Instant) -> (StreamFlowSample, Option<f64>) {
        let start = self.failure_ctx.ctx.start;
        let attempt_start = self.failure_ctx.attempt_start.unwrap_or(start);

        // Pure upstream TTFT: from successful attempt dispatch to first chunk received
        let upstream_ttft_ms = self
            .first_token_time
            .map(|t| (t.saturating_duration_since(attempt_start).as_secs_f64() * 1000.0).max(1.0));
        // End-to-end downstream TTFT: from client request start to first chunk yielded
        let downstream_ttft_ms = self
            .first_token_time
            .map(|t| (t.saturating_duration_since(start).as_secs_f64() * 1000.0).max(1.0));
        let ttlb_ms = now.saturating_duration_since(start).as_secs_f64() * 1000.0;

        // Accurate token calculation:
        // 1. If upstream emitted an explicit usage token count in terminal frame, strictly use it.
        // 2. Otherwise estimate based on actual content characters (approx 3.5 chars / token, bounded below by chunks).
        // 3. Never use raw SSE wire protocol bytes (which include hundreds of bytes of JSON boilerplate per chunk).
        let completion_tokens = if let Some(toks) = self.usage_completion_tokens {
            toks.max(1)
        } else if self.content_chars_emitted > 0 {
            // Standard NLP heuristic: ~3.5 chars per English token, ~1-2 chars per CJK token.
            // (content_chars / 3.0) bounded by chunks_emitted gives an accurate estimate.
            let est_tokens = (self.content_chars_emitted as f64 / 3.0).ceil() as u64;
            est_tokens.max(self.chunks_emitted.min(1))
        } else {
            // Pure control / thought frames or empty payload: fallback to chunks count
            self.chunks_emitted.max(1)
        };

        let tps = if let Some(ft) = self.first_token_time {
            let gen_dur = now.saturating_duration_since(ft).as_secs_f64();
            if gen_dur > 0.05 && completion_tokens > 0 {
                Some((completion_tokens as f64 / gen_dur).max(1.0))
            } else {
                None
            }
        } else {
            None
        };
        let (p50, p95, max) = gap_percentiles(self.gaps_ms.clone());
        let max_gap = if self.max_gap_ms > 0.0 {
            Some(self.max_gap_ms)
        } else {
            max
        };
        let avg_gap = if self.gaps_ms.is_empty() {
            None
        } else {
            Some(self.gaps_ms.iter().sum::<f64>() / self.gaps_ms.len() as f64)
        };
        let sample = StreamFlowSample {
            ttft_ms: upstream_ttft_ms,
            downstream_ttft_ms,
            ttlb_ms,
            chunks: self.chunks_emitted,
            bytes: self.bytes_emitted,
            max_gap_ms: max_gap,
            stall_count: self.stall_count,
            tps,
            tpot_p50_ms: p50,
            tpot_p95_ms: p95,
            tpot_mean_ms: avg_gap,
            prompt_tokens: self
                .usage_prompt_tokens
                .unwrap_or(self.failure_ctx.estimated_prompt_tokens),
            completion_tokens,
            cached_tokens: self.usage_cached_tokens.unwrap_or(0),
        };
        (sample, avg_gap)
    }

    fn emit(&self, provider: Option<String>, event: GatewayEvent) {
        let fctx = &self.failure_ctx;
        fctx.bus
            .append(&fctx.ctx, provider.or(Some(fctx.provider.clone())), event);
    }

    fn finish_stages(
        &self,
        upstream_ttft: Option<f64>,
        downstream_ttft: Option<f64>,
    ) -> StageTimings {
        let mut stages = self.failure_ctx.stages.lock().clone();
        if stages.upstream_ttft_ms.is_none() || upstream_ttft.is_some() {
            stages.upstream_ttft_ms = upstream_ttft;
        }
        stages.downstream_ttft_ms = downstream_ttft;
        stages
    }

    fn emit_failure(&self, reason: &str, flow: Option<StreamFlowSample>, stages: StageTimings) {
        let error = self
            .last_error
            .clone()
            .unwrap_or_else(|| reason.to_string());
        // 注意：StreamFailureError 多为上游模型厂商网络连接抖动或传输中断，
        // 属于不可行动的外部网络环境问题，不作为 Sentry 错误上报（仅通过 GatewayEvent 记录指标与流日志）。
        self.emit(
            None,
            GatewayEvent::StreamFailed {
                key_id: self.failure_ctx.key_id.clone(),
                error,
                flow,
                stages,
                request_snippet: self.failure_ctx.request_snippet.clone(),
            },
        );
    }
}

impl<S, E> Stream for TelemetryStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    type Item = Result<Bytes, E>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let res = std::pin::Pin::new(&mut self.inner).poll_next(cx);
        match res {
            std::task::Poll::Ready(Some(Ok(item))) => {
                self.observe_chunk(item.as_ref());
                if self.chunks_emitted.is_multiple_of(PROGRESS_EVERY) {
                    self.emit(
                        None,
                        GatewayEvent::StreamProgress {
                            chunks: self.chunks_emitted,
                            bytes: self.bytes_emitted,
                        },
                    );
                }
                std::task::Poll::Ready(Some(Ok(item)))
            }
            std::task::Poll::Ready(Some(Err(e))) => {
                self.has_error = true;
                self.last_error = Some(e.to_string());
                std::task::Poll::Ready(Some(Err(e)))
            }
            std::task::Poll::Ready(None) => {
                if !self.completed {
                    self.completed = true;
                    let now = Instant::now();
                    let (sample, _avg_gap) = self.build_flow(now);
                    let stages = self.finish_stages(sample.ttft_ms, sample.downstream_ttft_ms);
                    if self.has_error {
                        if let Some(hook) = self.budget_settlement.take() {
                            if self.chunks_emitted == 0 {
                                hook.cancel();
                            } else {
                                let comp = if sample.completion_tokens > 0 {
                                    sample.completion_tokens
                                } else {
                                    sample.chunks
                                };
                                let eff_prompt = if sample.prompt_tokens > 0 {
                                    sample.prompt_tokens
                                } else {
                                    self.failure_ctx.estimated_prompt_tokens
                                };
                                hook.settle(eff_prompt, comp, sample.cached_tokens);
                            }
                        }
                        self.emit_failure("stream terminated with error", Some(sample), stages);
                    } else {
                        if let Some(hook) = self.budget_settlement.take() {
                            let comp = if sample.completion_tokens > 0 {
                                sample.completion_tokens
                            } else {
                                sample.chunks.max(1)
                            };
                            let eff_prompt = if sample.prompt_tokens > 0 {
                                    sample.prompt_tokens
                                } else {
                                    self.failure_ctx.estimated_prompt_tokens
                                };
                                hook.settle(eff_prompt, comp, sample.cached_tokens);
                        }
                        let resp_snippet = if !self.collected_text.is_empty() {
                            Some(self.collected_text.clone())
                        } else {
                            None
                        };
                        if let (Some(pool), Some(kid)) = (
                            self.failure_ctx.key_pool.as_ref(),
                            self.failure_ctx.key_id.as_deref(),
                        ) {
                            let wall_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            let prompt = sample.prompt_tokens;
                            let comp = if sample.completion_tokens > 0 {
                                sample.completion_tokens
                            } else {
                                sample.chunks.max(1)
                            };
                            pool.record_tokens(kid, wall_ms, prompt, comp, sample.cached_tokens);
                        }
                        self.emit(
                            None,
                            GatewayEvent::StreamCompleted {
                                key_id: self.failure_ctx.key_id.clone(),
                                flow: sample,
                                stages,
                                request_snippet: self.failure_ctx.request_snippet.clone(),
                                response_snippet: resp_snippet,
                            },
                        );
                    }
                }
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl<S> Drop for TelemetryStream<S> {
    fn drop(&mut self) {
        if !self.completed {
            self.completed = true;
            let now = Instant::now();

            // Record only genuine failures, not client-side cancellations:
            // - transport error seen before drop, or
            // - stream died before the first chunk (never reached TTFT).
            // A client disconnect after chunks flowed is a cancel, not an error.
            let (sample, _avg_gap) = self.build_flow(now);
            if let (Some(pool), Some(kid)) = (
                self.failure_ctx.key_pool.as_ref(),
                self.failure_ctx.key_id.as_deref(),
            ) {
                let wall_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let prompt = sample.prompt_tokens;
                let comp = if sample.completion_tokens > 0 {
                    sample.completion_tokens
                } else {
                    sample.chunks
                };
                if prompt > 0 || comp > 0 {
                    pool.record_tokens(kid, wall_ms, prompt, comp, sample.cached_tokens);
                }
            }
            if let Some(hook) = self.budget_settlement.take() {
                if self.chunks_emitted == 0 {
                    hook.cancel();
                } else {
                    let comp = if sample.completion_tokens > 0 {
                        sample.completion_tokens
                    } else {
                        sample.chunks
                    };
                    let eff_prompt = if sample.prompt_tokens > 0 {
                                    sample.prompt_tokens
                                } else {
                                    self.failure_ctx.estimated_prompt_tokens
                                };
                                hook.settle(eff_prompt, comp, sample.cached_tokens);
                }
            }
            if self.has_error || self.chunks_emitted == 0 {
                let stages = self.finish_stages(sample.ttft_ms, sample.downstream_ttft_ms);
                self.emit_failure("stream dropped before completion", Some(sample), stages);
            } else {
                let ttlb_ms = now
                    .saturating_duration_since(self.failure_ctx.ctx.start)
                    .as_secs_f64()
                    * 1000.0;
                self.emit(
                    None,
                    GatewayEvent::StreamCancelled {
                        key_id: self.failure_ctx.key_id.clone(),
                        chunks: self.chunks_emitted,
                        bytes: self.bytes_emitted,
                        ttlb_ms,
                        request_snippet: self.failure_ctx.request_snippet.clone(),
                    },
                );
            }
        }
    }
}

/// Quick extraction of real content characters and usage tokens from SSE chunk bytes.
/// Inspects `data:` lines for delta text and usage objects to prevent wire JSON boilerplate
/// from inflating completion token counts and distorting TPS.
fn estimate_tokens_from_sse_bytes(
    raw: &[u8],
) -> (usize, Option<u64>, Option<u64>, Option<u64>, String) {
    let Ok(text) = std::str::from_utf8(raw) else {
        return (0, None, None, None, String::new());
    };

    let mut content_chars = 0;
    let mut usage_completion = None;
    let mut usage_prompt = None;
    let mut usage_cached = None;
    let mut text_delta = String::new();

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line).trim();
        let Some(data_str) = line.strip_prefix("data:") else {
            continue;
        };
        let data_str = data_str.trim();
        if data_str.is_empty() || data_str == "[DONE]" {
            continue;
        }

        let Ok(val) = serde_json::from_str::<serde_json::Value>(data_str) else {
            continue;
        };

        if let Some(obj) = val.as_object() {
            // 1. Inspect usage if present
            let (prompt, completion, cached) = extract_usage_tokens(&val);
            if prompt > 0 || completion > 0 || cached > 0 {
                usage_prompt = Some(prompt);
                usage_completion = Some(completion);
                usage_cached = Some(cached);
            }

            // 2. OpenAI Choices delta
            if let Some(choices) = obj.get("choices").and_then(|c| c.as_array()) {
                for ch in choices {
                    if let Some(delta) = ch.get("delta").and_then(|d| d.as_object()) {
                        if let Some(c) = delta.get("content").and_then(|s| s.as_str()) {
                            content_chars += c.len();
                            text_delta.push_str(c);
                        }
                        if let Some(rc) = delta.get("reasoning_content").and_then(|s| s.as_str()) {
                            content_chars += rc.len();
                            text_delta.push_str(rc);
                        }
                    }
                }
            }

            // 3. Anthropic ContentBlockDelta / MessageDelta
            if let Some(delta) = obj.get("delta").and_then(|d| d.as_object()) {
                if let Some(t) = delta
                    .get("text")
                    .or_else(|| delta.get("thinking"))
                    .and_then(|s| s.as_str())
                {
                    content_chars += t.len();
                    text_delta.push_str(t);
                }
            }

            // 4. Responses output_text.delta
            if let Some(d) = obj.get("delta").and_then(|s| s.as_str()) {
                content_chars += d.len();
                text_delta.push_str(d);
            }
        }
    }

    (
        content_chars,
        usage_completion,
        usage_prompt,
        usage_cached,
        text_delta,
    )
}

/// Wrap a downstream byte stream with telemetry and an automatic SSE heartbeat guard
/// so downstream clients (and intermediate proxies) do not experience idle read timeouts
/// during long upstream reasoning or scheduling pauses.
pub fn wrap_telemetry_stream<S, E>(
    stream: S,
    failure_ctx: StreamFailureContext,
) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + std::fmt::Display + 'static,
{
    downstream_heartbeat_guard(
        TelemetryStream::new(crate::loop_guard::loop_guard_stream(stream), failure_ctx),
        DEFAULT_DOWNSTREAM_HEARTBEAT_INTERVAL,
    )
}

/// Same as [`wrap_telemetry_stream`], plus an optional [`StreamBudgetSettlement`]
/// hook that settles concurrent budget reservations and records upstream spend
/// when the stream finishes or drops.
pub fn wrap_telemetry_stream_with_budget<S, E>(
    stream: S,
    failure_ctx: StreamFailureContext,
    budget_settlement: Option<StreamBudgetSettlement>,
) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + std::fmt::Display + 'static,
{
    downstream_heartbeat_guard(
        TelemetryStream::new(crate::loop_guard::loop_guard_stream(stream), failure_ctx)
            .with_budget_settlement(budget_settlement),
        DEFAULT_DOWNSTREAM_HEARTBEAT_INTERVAL,
    )
}

/// Format a protocol-appropriate SSE error frame for a mid-stream stall error
/// so downstream clients receive an explicit terminal error instead of an abrupt
/// HTTP chunk truncation / RST_STREAM.
pub fn format_stream_error_sse(endpoint: &str, message: &str) -> Bytes {
    let body = if endpoint.contains("/messages") {
        format!(
            "event: error\ndata: {}\n\n",
            serde_json::json!({
                "type": "error",
                "error": {
                    "type": "overloaded_error",
                    "message": message,
                }
            })
        )
    } else if endpoint.contains("/responses") {
        format!(
            "event: response.failed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {
                        "code": "upstream_stall",
                        "message": message,
                    }
                }
            })
        )
    } else {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({
                "error": {
                    "message": message,
                    "type": "server_error",
                    "code": "upstream_stall",
                }
            })
        )
    };
    Bytes::from(body)
}

fn is_stall_error_message(msg: &str) -> bool {
    msg.contains("stalled after") || msg.contains("stream stalled")
}

/// Convert mid-stream stall errors (`StallError::Stall`) into a terminal
/// protocol-level SSE error frame and close the stream cleanly. Non-stall
/// errors pass through untouched so existing error semantics are preserved.
pub fn stall_error_to_sse<S, E>(
    stream: S,
    endpoint: impl Into<String>,
) -> futures_util::stream::BoxStream<'static, Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + std::fmt::Display + 'static,
{
    let endpoint = endpoint.into();
    futures_util::stream::unfold(
        (stream, endpoint, false),
        |(mut inner, endpoint, done)| async move {
            if done {
                return None;
            }
            match inner.next().await {
                Some(Ok(bytes)) => Some((Ok(bytes), (inner, endpoint, false))),
                Some(Err(e)) => {
                    let msg = e.to_string();
                    if is_stall_error_message(&msg) {
                        let frame = format_stream_error_sse(&endpoint, &msg);
                        Some((Ok(frame), (inner, endpoint, true)))
                    } else {
                        Some((Err(e), (inner, endpoint, true)))
                    }
                }
                None => None,
            }
        },
    )
    .boxed()
}

/// Like [`wrap_telemetry_stream`], but additionally translates mid-stream
/// `StallError::Stall` items into a protocol-level SSE error frame at the
/// outermost layer so `TelemetryStream` still records `StreamFailed`.
pub fn wrap_telemetry_sse_stream<S, E>(
    stream: S,
    failure_ctx: StreamFailureContext,
) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + std::fmt::Display + 'static,
{
    let endpoint = failure_ctx.ctx.endpoint.clone();
    stall_error_to_sse(wrap_telemetry_stream(stream, failure_ctx), endpoint)
}

/// Same as [`wrap_telemetry_sse_stream`], plus an optional [`StreamBudgetSettlement`]
/// hook for concurrency-aware reservation settlement and upstream spend-cap tracking.
pub fn wrap_telemetry_sse_stream_with_budget<S, E>(
    stream: S,
    failure_ctx: StreamFailureContext,
    budget_settlement: Option<StreamBudgetSettlement>,
) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + std::fmt::Display + 'static,
{
    let endpoint = failure_ctx.ctx.endpoint.clone();
    stall_error_to_sse(
        wrap_telemetry_stream_with_budget(stream, failure_ctx, budget_settlement),
        endpoint,
    )
}

fn parse_lenient_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().map(|f| f as u64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// Extract prompt_tokens, completion_tokens, and cached_tokens from OpenAI/Anthropic/Antigravity JSON usage object
pub fn extract_usage_tokens(val: &serde_json::Value) -> (u64, u64, u64) {
    let usage_opt = val
        .get("usage")
        .or_else(|| val.get("response").and_then(|r| r.get("usage")))
        .or_else(|| val.get("message").and_then(|m| m.get("usage")))
        .or_else(|| val.get("usageMetadata"));

    if let Some(usage) = usage_opt {
        let (prompt, cached) =
            if let Some(p) = usage.get("prompt_tokens").and_then(parse_lenient_u64) {
                let cached = usage
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .or_else(|| usage.get("cached_tokens"))
                    .or_else(|| usage.get("prompt_cache_hit_tokens"))
                    .and_then(parse_lenient_u64)
                    .unwrap_or(0);
                (p, cached)
            } else if let Some(input) = usage.get("input_tokens").and_then(parse_lenient_u64) {
                // Anthropic 兼容处理：总 Prompt = input + cache_read + cache_creation
                let cached_read = usage
                    .get("cache_read_input_tokens")
                    .and_then(parse_lenient_u64)
                    .unwrap_or(0);
                let cached_create = usage
                    .get("cache_creation_input_tokens")
                    .and_then(parse_lenient_u64)
                    .unwrap_or(0);
                let total_prompt = input
                    .saturating_add(cached_read)
                    .saturating_add(cached_create);
                (total_prompt, cached_read)
            } else if let Some(ptc) = usage.get("promptTokenCount").and_then(parse_lenient_u64) {
                // Gemini / Antigravity
                let cached = usage
                    .get("cachedContentTokenCount")
                    .and_then(parse_lenient_u64)
                    .unwrap_or(0);
                (ptc, cached)
            } else {
                (0, 0)
            };

        let completion = usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .or_else(|| usage.get("candidatesTokenCount"))
            .and_then(parse_lenient_u64)
            .unwrap_or(0);

        (prompt, completion, cached)
    } else {
        (0, 0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use ponyllm_core::telemetry::{FlightRecorder, GatewayEvent, MetricsCollector};

    fn bytes_stream(
        chunks: Vec<Bytes>,
    ) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
        futures_util::stream::iter(chunks.into_iter().map(Ok::<Bytes, std::io::Error>))
    }

    #[tokio::test]
    async fn test_extract_event_split_across_chunks() {
        let s = bytes_stream(vec![
            Bytes::from_static(b"data: {\"a\":1}\n"),
            Bytes::from_static(b"\ndata: {\"b\":2}\n\n"),
        ]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[0].event, "message");
        assert_eq!(events[1].data, "{\"b\":2}");
    }

    #[tokio::test]
    async fn test_extract_event_crlf() {
        let s = bytes_stream(vec![Bytes::from_static(
            b"event: message_start\r\ndata: {\"x\":1}\r\n\r\n",
        )]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message_start");
        assert_eq!(events[0].data, "{\"x\":1}");
    }

    #[tokio::test]
    async fn test_multiple_events_in_single_chunk() {
        let chunk =
            Bytes::from_static(b"data: first\n\ndata: second\n\nevent: custom\ndata: third\n\n");
        let s = bytes_stream(vec![chunk]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].data, "first");
        assert_eq!(events[1].data, "second");
        assert_eq!(events[2].event, "custom");
        assert_eq!(events[2].data, "third");
    }

    #[tokio::test]
    async fn test_parse_multiline_data_preserves_indentation() {
        // According to W3C SSE, only the first space after 'data:' is stripped.
        let s = bytes_stream(vec![Bytes::from_static(b"data:    def foo():\n\n")]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "   def foo():");
    }

    #[tokio::test]
    async fn test_parse_multiline_data() {
        let s = bytes_stream(vec![Bytes::from_static(b"data: line1\ndata: line2\n\n")]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[tokio::test]
    async fn test_eof_partial_frame_is_discarded() {
        let s = bytes_stream(vec![Bytes::from_static(
            b"data: truncated-without-blank-line",
        )]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert!(
            events.is_empty(),
            "partial EOF frame must not surface: {events:?}"
        );
    }

    #[tokio::test]
    async fn test_oversized_frame_is_shed_and_stream_survives() {
        let big = vec![b'x'; MAX_SSE_FRAME_BYTES + 1024];
        let mut first = b"data: ".to_vec();
        first.extend_from_slice(&big);
        first.extend_from_slice(b"\n\n");
        let s = bytes_stream(vec![
            Bytes::from(first),
            Bytes::from_static(b"data: ok\n\n"),
        ]);
        let events: Vec<SseEvent> = sse_event_stream(s).map(|r| r.unwrap()).collect().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }

    #[tokio::test]
    async fn test_anthropic_to_openai_append_done() {
        // Feed a minimal Anthropic message_start + message_stop and ensure
        // output is OpenAI SSE framing terminated by [DONE].
        let start = format!(
            "event: message_start\ndata: {}\n\n",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg_1", "type": "message", "role": "assistant",
                            "content": [], "model": "claude", "stop_reason": null,
                            "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 0}}
            })
        );
        let s = bytes_stream(vec![Bytes::from(start)]);
        let out: Vec<String> = anthropic_sse_to_openai_stream(s, "fallback")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        assert!(
            out.iter().any(|f| f.starts_with("data: {\"id\":\"msg_1\"")),
            "missing message_start chunk: {out:?}"
        );
        assert!(
            out.last().unwrap().contains("[DONE]"),
            "missing [DONE]: {out:?}"
        );
    }

    #[tokio::test]
    async fn test_openai_to_anthropic_emits_anthropic_events() {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "deepseek-v4-flash",
            "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]
        });
        let s = bytes_stream(vec![Bytes::from(format!("data: {}\n\n", chunk))]);
        let out: Vec<String> = openai_sse_to_anthropic_stream(s, "fallback")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        assert!(!out.is_empty(), "no anthropic events emitted");
        assert!(
            out[0].starts_with("event: "),
            "not anthropic framing: {out:?}"
        );
        assert!(
            out[0].contains("message_start"),
            "missing message_start: {out:?}"
        );
        let has_delta = out.iter().any(|f| f.contains("content_block_delta"));
        assert!(has_delta, "missing content_block_delta: {out:?}");
    }

    #[tokio::test]
    async fn test_openai_to_anthropic_synthesizes_stop_when_upstream_omits_finish() {
        // Upstream never sends finish_reason — only content deltas and [DONE].
        // The translator must synthesize message_delta + message_stop at EOF.
        let chunk = serde_json::json!({
            "id": "chatcmpl-2", "object": "chat.completion.chunk", "created": 1,
            "model": "deepseek-v4-flash",
            "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]
        });
        let s = bytes_stream(vec![
            Bytes::from(format!("data: {}\n\n", chunk)),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);
        let out: Vec<String> = openai_sse_to_anthropic_stream(s, "fallback")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("event: message_stop"),
            "missing synthesized message_stop: {joined}"
        );
        assert!(
            joined.contains("event: message_delta"),
            "missing synthesized message_delta: {joined}"
        );
    }

    #[tokio::test]
    async fn test_telemetry_stream_records_flow_and_completion_frame() {
        use crate::frames::FrameConverter;
        use ponyllm_core::telemetry::{EventBus, EventCtx, MetricsProjection, StreamProjection};

        let metrics = Arc::new(MetricsCollector::new());
        let recorder = Arc::new(FlightRecorder::new(10));
        let bus = Arc::new(EventBus::new(100));
        bus.add_projection(Arc::new(MetricsProjection::new(metrics.clone())));
        let stream_proj = Arc::new(StreamProjection::default());
        bus.add_projection(stream_proj.clone());
        bus.add_projection(Arc::new(FrameConverter::new(recorder.clone())));
        let start = Instant::now();
        let ctx = StreamFailureContext {
            bus: bus.clone(),
            ctx: EventCtx::new("req-flow-1", "/v1/chat/completions", start),
            provider: "opencode-zen".to_string(),
            stages: Arc::new(Mutex::new(StageTimings::default())),
            request_snippet: None,
            estimated_prompt_tokens: 10,
            attempt_start: Some(start),
            key_pool: None,
            key_id: None,
            sentry: None,
        };
        let s = bytes_stream(vec![
            Bytes::from_static(b"data: one\n\n"),
            Bytes::from_static(b"data: two\n\n"),
            Bytes::from_static(b"data: three\n\n"),
        ]);
        let monitored = wrap_telemetry_stream(s, ctx);
        let out: Vec<Bytes> = monitored.map(|r| r.unwrap()).collect().await;
        assert_eq!(out.len(), 3);
        let summary = metrics.get_summary();
        assert_eq!(summary.stream.stream_count, 1);
        assert_eq!(summary.stream.total_chunks, 3);
        assert!(summary.stream.avg_ttft_ms.is_some());
        assert_eq!(stream_proj.node_for("opencode-zen").get_stream_count(), 1);
        // trace stitches the single-append journey by request_id
        let trace = bus.trace_for("req-flow-1");
        assert!(trace
            .iter()
            .any(|e| matches!(e.event, GatewayEvent::StreamCompleted { .. })));
        let frames = recorder.get_recent_frames();
        let done = frames.iter().find(|f| f.response_snippet.is_some());
        let done = done.expect("completion frame kept");
        let flow = done.stream_flow.as_ref().expect("flow detail kept");
        assert_eq!(flow.chunks, Some(3));
        assert!(flow.ttft_ms.is_some());
    }

    #[tokio::test]
    async fn test_responses_to_chat_stream_wrapper() {
        let created = format!(
            "event: response.created\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "resp_1", "object": "response", "status": "in_progress", "model": "m", "output": []}
            })
        );
        let delta = format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.output_text.delta",
                "response_id": "resp_1", "item_id": "it_0",
                "output_index": 0, "content_index": 0, "delta": "hello"
            })
        );
        let done = format!(
            "event: response.completed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp_1", "object": "response", "status": "completed", "model": "m",
                    "output": [], "usage": {"total_tokens": 9, "input_tokens": 6, "output_tokens": 3}}
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(created),
            Bytes::from(delta),
            Bytes::from(done),
        ]);
        let out: Vec<String> = responses_sse_to_chat_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("\"content\":\"hello\""),
            "missing text chunk: {joined}"
        );
        assert!(
            joined.contains("\"finish_reason\":\"stop\""),
            "missing finish: {joined}"
        );
        assert!(out.last().unwrap().contains("[DONE]"), "missing [DONE]");
    }

    #[tokio::test]
    async fn test_chat_to_responses_stream_wrapper() {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "m",
            "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]
        });
        let fin = serde_json::json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "m",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        let s = bytes_stream(vec![
            Bytes::from(format!("data: {}\n\n", chunk)),
            Bytes::from(format!("data: {}\n\n", fin)),
        ]);
        let out: Vec<String> = chat_sse_to_responses_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("event: response.created"),
            "missing created: {joined}"
        );
        assert!(
            joined.contains("event: response.output_text.delta"),
            "missing delta: {joined}"
        );
        assert!(
            joined.contains("event: response.completed"),
            "missing completed: {joined}"
        );
    }

    #[tokio::test]
    async fn test_chat_to_responses_synthesizes_completed_at_eof() {
        let chunk = serde_json::json!({
            "id": "chatcmpl-9", "object": "chat.completion.chunk", "created": 1,
            "model": "m",
            "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": null}]
        });
        let s = bytes_stream(vec![Bytes::from(format!("data: {}\n\n", chunk))]);
        let out: Vec<String> = chat_sse_to_responses_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("event: response.completed"),
            "missing synthesized completed: {joined}"
        );
    }

    #[tokio::test]
    async fn test_responses_to_anthropic_stream_wrapper() {
        let created = format!(
            "event: response.created\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "resp_2", "object": "response", "status": "in_progress", "model": "m", "output": []}
            })
        );
        let delta = format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.output_text.delta",
                "response_id": "resp_2", "item_id": "it_0",
                "output_index": 0, "content_index": 0, "delta": "yo"
            })
        );
        let done = format!(
            "event: response.completed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp_2", "object": "response", "status": "completed", "model": "m",
                    "output": [], "usage": {"total_tokens": 5, "input_tokens": 3, "output_tokens": 2}}
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(created),
            Bytes::from(delta),
            Bytes::from(done),
        ]);
        let out: Vec<String> = responses_sse_to_anthropic_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("event: message_start"),
            "missing start: {joined}"
        );
        assert!(
            joined.contains("content_block_delta"),
            "missing delta: {joined}"
        );
        assert!(
            joined.contains("event: message_stop"),
            "missing stop: {joined}"
        );
    }

    #[tokio::test]
    async fn test_anthropic_to_responses_stream_wrapper() {
        let start = format!(
            "event: message_start\ndata: {}\n\n",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg_3", "type": "message", "role": "assistant",
                            "content": [], "model": "m", "stop_reason": null,
                            "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 0}}
            })
        );
        let delta = format!(
            "event: content_block_delta\ndata: {}\n\n",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "hey"}
            })
        );
        let stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let s = bytes_stream(vec![
            Bytes::from(start),
            Bytes::from(delta),
            Bytes::from_static(stop.as_bytes()),
        ]);
        let out: Vec<String> = anthropic_sse_to_responses_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("event: response.created"),
            "missing created: {joined}"
        );
        assert!(
            joined.contains("event: response.output_text.delta"),
            "missing delta: {joined}"
        );
        assert!(
            joined.contains("event: response.completed"),
            "missing completed: {joined}"
        );
    }

    #[tokio::test]
    async fn test_responses_to_chat_synthesizes_finish_at_eof_when_upstream_omits_done() {
        let created = format!(
            "event: response.created\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "resp_eof", "object": "response", "status": "in_progress", "model": "m", "output": []}
            })
        );
        let delta = format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.output_text.delta",
                "response_id": "resp_eof", "item_id": "it_eof",
                "output_index": 0, "content_index": 0, "delta": "world"
            })
        );
        // Upstream closes stream here without sending response.completed or response.done!
        let s = bytes_stream(vec![Bytes::from(created), Bytes::from(delta)]);
        let out: Vec<String> = responses_sse_to_chat_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("\"content\":\"world\""),
            "missing content: {joined}"
        );
        assert!(
            joined.contains("\"finish_reason\":\"stop\""),
            "must synthesize finish_reason:stop at EOF so clients never fail with 'Stream ended without finish_reason': {joined}"
        );
        assert!(
            out.last().unwrap().contains("[DONE]"),
            "missing [DONE]: {out:?}"
        );
    }

    #[tokio::test]
    async fn test_responses_to_chat_failed_surfaces_stream_error_not_other() {
        // Upstream `response.failed` must surface as a stream error item
        // carrying the upstream code/message — never as a synthesized
        // `finish_reason:"other"` success chunk.
        let delta = format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.output_text.delta",
                "response_id": "resp_f", "item_id": "it_f",
                "output_index": 0, "content_index": 0, "delta": "partial"
            })
        );
        let failed = format!(
            "event: response.failed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.failed",
                "response": {"id": "resp_f", "object": "response", "status": "failed",
                    "model": "m", "output": [],
                    "error": {"code": "server_error", "message": "upstream blew up"}}
            })
        );
        let s = bytes_stream(vec![Bytes::from(delta), Bytes::from(failed)]);
        let out: Vec<Result<Bytes, ResponsesChatStreamError>> =
            responses_sse_to_chat_stream(s, "m").collect().await;
        let ok_text: String = out
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        let err_text: String = out
            .iter()
            .filter_map(|r| r.as_ref().err())
            .map(|e| e.to_string())
            .collect();
        assert!(
            ok_text.contains("\"content\":\"partial\""),
            "partial content before failure must still flow: {ok_text}"
        );
        assert!(
            !ok_text.contains("\"finish_reason\":\"other\""),
            "must never synthesize finish_reason:other for a failed upstream: {ok_text}"
        );
        assert!(
            !ok_text.contains("\"finish_reason\":\"stop\""),
            "must not synthesize a success stop chunk after failure: {ok_text}"
        );
        assert!(
            err_text.contains("server_error") && err_text.contains("upstream blew up"),
            "stream error must retain upstream code/message: {err_text}"
        );
        assert!(
            ok_text.contains("[DONE]"),
            "EOF tail still terminates the (truncated) stream: {ok_text}"
        );
    }

    #[tokio::test]
    async fn test_responses_to_chat_failed_without_error_payload_still_errors() {
        // `response.failed` with no error object falls back to the
        // status/id reason — still a stream error, never `other`.
        let failed = format!(
            "event: response.failed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.failed",
                "response": {"id": "resp_n", "object": "response", "status": "failed",
                    "model": "m", "output": []}
            })
        );
        let s = bytes_stream(vec![Bytes::from(failed)]);
        let out: Vec<Result<Bytes, ResponsesChatStreamError>> =
            responses_sse_to_chat_stream(s, "m").collect().await;
        assert!(
            out.iter().any(|r| r.is_err()),
            "failed without error payload must still surface a stream error: {out:?}"
        );
        let ok_text: String = out
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert!(
            !ok_text.contains("finish_reason"),
            "no terminal finish chunk at all after failure: {ok_text}"
        );
    }

    #[tokio::test]
    async fn test_responses_to_chat_transport_error_still_surfaces() {
        // A mid-stream transport failure keeps flowing as a stream error item
        // (and also suppresses the EOF success synthesis).
        let delta = Bytes::from_static(b"data: {\"type\":\"response.output_text.delta\",\"response_id\":\"r\",\"item_id\":\"i\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi\"}\n\n");
        let s = futures_util::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(delta),
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "conn reset",
            )),
        ]);
        let out: Vec<Result<Bytes, ResponsesChatStreamError>> =
            responses_sse_to_chat_stream(s, "m").collect().await;
        let errs: Vec<String> = out
            .iter()
            .filter_map(|r| r.as_ref().err())
            .map(|e| e.to_string())
            .collect();
        assert_eq!(errs.len(), 1, "exactly one stream error expected: {out:?}");
        assert!(
            matches!(
                out.iter().find(|r| r.is_err()),
                Some(Err(ResponsesChatStreamError::Transport(_)))
            ),
            "transport failure must map to Transport: {out:?}"
        );
        assert!(errs[0].contains("conn reset"), "detail retained: {errs:?}");
    }

    #[tokio::test]
    async fn test_responses_to_chat_failed_is_recorded_as_stream_failed() {
        use crate::frames::FrameConverter;
        use ponyllm_core::telemetry::{EventBus, EventCtx, MetricsProjection, StreamProjection};

        let metrics = Arc::new(MetricsCollector::new());
        let recorder = Arc::new(FlightRecorder::new(10));
        let bus = Arc::new(EventBus::new(100));
        bus.add_projection(Arc::new(MetricsProjection::new(metrics.clone())));
        let stream_proj = Arc::new(StreamProjection::default());
        bus.add_projection(stream_proj.clone());
        bus.add_projection(Arc::new(FrameConverter::new(recorder.clone())));
        let start = Instant::now();
        let ctx = StreamFailureContext {
            bus: bus.clone(),
            ctx: EventCtx::new("req-failed-1", "/v1/chat/completions", start),
            provider: "spark-fail".to_string(),
            stages: Arc::new(Mutex::new(StageTimings::default())),
            request_snippet: None,
            estimated_prompt_tokens: 10,
            attempt_start: Some(start),
            key_pool: None,
            key_id: None,
            sentry: None,
        };
        let failed = format!(
            "event: response.failed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.failed",
                "response": {"id": "resp_f", "object": "response", "status": "failed",
                    "model": "m", "output": [],
                    "error": {"code": "server_error", "message": "upstream exploded"}}
            })
        );
        let s = bytes_stream(vec![Bytes::from(failed)]);
        let inner = responses_sse_to_chat_stream(s, "m");
        let monitored = wrap_telemetry_stream(inner, ctx);
        let out: Vec<Result<Bytes, ResponsesChatStreamError>> = monitored.collect().await;
        assert!(
            out.iter().any(|r| r.is_err()),
            "failure must surface as a stream error item: {out:?}"
        );
        let trace = bus.trace_for("req-failed-1");
        assert!(
            trace
                .iter()
                .any(|e| matches!(e.event, GatewayEvent::StreamFailed { .. })),
            "telemetry must record StreamFailed (not Completed): {:?}",
            trace
                .iter()
                .map(|e| format!("{:?}", e.event))
                .collect::<Vec<_>>()
        );
        assert!(
            !trace
                .iter()
                .any(|e| matches!(e.event, GatewayEvent::StreamCompleted { .. })),
            "a failed stream must never record StreamCompleted"
        );
    }

    #[tokio::test]
    async fn test_anthropic_to_openai_synthesizes_finish_at_eof_when_upstream_omits_stop() {
        let start = format!(
            "event: message_start\ndata: {}\n\n",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg_eof", "type": "message", "role": "assistant",
                            "content": [], "model": "m", "stop_reason": null,
                            "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 0}}
            })
        );
        let delta = format!(
            "event: content_block_delta\ndata: {}\n\n",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "streaming content"}
            })
        );
        // Upstream abruptly ends without message_delta(stop_reason) or message_stop!
        let s = bytes_stream(vec![Bytes::from(start), Bytes::from(delta)]);
        let out: Vec<String> = anthropic_sse_to_openai_stream(s, "m")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;
        let joined = out.join("");
        assert!(
            joined.contains("\"content\":\"streaming content\""),
            "missing content: {joined}"
        );
        assert!(
            joined.contains("\"finish_reason\":\"stop\""),
            "must synthesize finish_reason:stop at EOF for anthropic->openai: {joined}"
        );
        assert!(
            out.last().unwrap().contains("[DONE]"),
            "missing [DONE]: {out:?}"
        );
    }

    #[tokio::test]
    async fn test_collect_antigravity_sse_to_json() {
        let chunk1 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"text": "Hello, "}]
                        }
                    }]
                }
            })
        );
        let chunk2 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"text": "world!"}]
                        },
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 5,
                        "candidatesTokenCount": 2,
                        "totalTokenCount": 7
                    }
                }
            })
        );
        let done = "data: [DONE]\n\n";

        let s = bytes_stream(vec![
            Bytes::from(chunk1),
            Bytes::from(chunk2),
            Bytes::from_static(done.as_bytes()),
        ]);

        let json_val = collect_antigravity_sse_to_json(s)
            .await
            .expect("collect should succeed");
        assert_eq!(
            json_val["candidates"][0]["content"]["parts"][0]["text"],
            "Hello, world!"
        );
        assert_eq!(json_val["candidates"][0]["finishReason"], "STOP");
        assert_eq!(json_val["usageMetadata"]["totalTokenCount"], 7);
    }

    #[tokio::test]
    async fn test_collect_sse_with_error_returns_err() {
        let err_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "error": {
                    "code": 503,
                    "message": "The model is overloaded."
                }
            })
        );
        let s = bytes_stream(vec![Bytes::from(err_chunk)]);
        let res = collect_antigravity_sse_to_json(s).await;
        assert!(res.is_err());
        let err_msg = res.unwrap_err();
        assert!(
            err_msg.contains("Antigravity stream error frame: The model is overloaded."),
            "actual: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_collect_sse_with_response_error_returns_err() {
        let err_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "error": {
                        "code": 429,
                        "message": "Resource has been exhausted"
                    }
                }
            })
        );
        let s = bytes_stream(vec![Bytes::from(err_chunk)]);
        let res = collect_antigravity_sse_to_json(s).await;
        assert!(res.is_err());
        let err_msg = res.unwrap_err();
        assert!(
            err_msg.contains("Antigravity stream error frame: Resource has been exhausted"),
            "actual: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_sse_chunk_timeout_guard() {
        let stream = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
        let res = collect_antigravity_sse_to_json_with_timeout(
            stream,
            std::time::Duration::from_millis(30),
        )
        .await;
        assert!(res.is_err());
        let err_msg = res.unwrap_err();
        assert!(
            err_msg.contains("Antigravity SSE stream stalled:"),
            "actual: {}",
            err_msg
        );
        assert!(
            err_msg.contains("chunk timeout exceeded"),
            "actual: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_collect_antigravity_sse_only_thought_zero_text_content() {
        let chunk1 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"thought": true, "text": "Thinking process only..."}]
                        },
                        "finishReason": "MAX_TOKENS"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 10,
                        "candidatesTokenCount": 2048,
                        "totalTokenCount": 2058
                    }
                }
            })
        );
        let done = "data: [DONE]\n\n";

        let s = bytes_stream(vec![
            Bytes::from(chunk1),
            Bytes::from_static(done.as_bytes()),
        ]);

        let json_val = collect_antigravity_sse_to_json(s)
            .await
            .expect("collect should succeed");
        assert_eq!(
            json_val["candidates"][0]["content"]["parts"][0]["text"],
            "Thinking process only..."
        );
        assert_eq!(
            json_val["candidates"][0]["content"]["parts"][0]["thought"],
            true
        );
        assert_eq!(json_val["candidates"][0]["finishReason"], "MAX_TOKENS");
        assert_eq!(json_val["usageMetadata"]["candidatesTokenCount"], 2048);
    }

    #[tokio::test]
    async fn test_collect_thoughts_only_stop_succeeds_r4() {
        // R4: thoughts-only + STOP is a SUCCESS carrying reasoning (unified
        // with the preamble). Only zero-text AND zero-thought STOP retries.
        let chunk1 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"thought": true, "text": "Thinking process only..."}]
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(chunk1),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);
        let json_val = collect_antigravity_sse_to_json(s)
            .await
            .expect("thoughts-only STOP must succeed (R4)");
        assert_eq!(json_val["candidates"][0]["finishReason"], "STOP");
        assert_eq!(
            json_val["candidates"][0]["content"]["parts"][0]["text"],
            "Thinking process only..."
        );

        // Lock translator contract: thoughts-only must yield content: "" and reasoning_content: "Thinking process only..."
        let chat_resp = ponyllm_protocol::translator::antigravity_to_chat_response(
            &json_val,
            "gemini-3.8-flash-high",
        );
        assert_eq!(chat_resp["choices"][0]["message"]["content"], "");
        assert_eq!(
            chat_resp["choices"][0]["message"]["reasoning_content"],
            "Thinking process only..."
        );
        assert_eq!(chat_resp["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn test_empty_stop_frame_count_parses_trailer() {
        // R3: the [frames=N] trailer drives the deterministic detector.
        assert_eq!(
            empty_stop_frame_count("Antigravity stream completed with zero text and zero tool calls (transient empty STOP) [frames=0]"),
            Some(0)
        );
        assert_eq!(
            empty_stop_frame_count("Antigravity stream completed with zero text and zero tool calls (transient empty STOP) [frames=12]"),
            Some(12)
        );
        // Legacy strings without the trailer: None => purely transient.
        assert_eq!(
            empty_stop_frame_count("Antigravity stream completed with zero text and zero tool calls (transient empty STOP)"),
            None
        );
        assert_eq!(empty_stop_frame_count("some other error"), None);
    }

    #[tokio::test]
    async fn test_collect_antigravity_sse_zero_content_stop_returns_err() {
        // When upstream sends a STOP finishReason with zero text and zero tool calls,
        // collect_antigravity_sse_to_json returns an Err to trigger transparent gateway-side retry.
        let chunk1 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": []
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(chunk1),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);

        let res = collect_antigravity_sse_to_json(s).await;
        assert!(
            res.is_err(),
            "Must return Err on transient empty STOP to trigger gateway retry"
        );
        let err_msg = res.unwrap_err();
        assert!(
            err_msg.contains("transient empty STOP"),
            "Error message must indicate transient empty STOP: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_antigravity_sse_to_openai_stream_zero_content_emits_error_frame() {
        // When upstream sends a candidate that has only empty parts or no content
        // followed by finishReason STOP, antigravity_sse_to_openai_stream preserves the standard
        // finish_reason: "stop" chunk so downstream OpenAI clients (such as DSH / pi-ai) can
        // cleanly detect the empty completion and engage native retry (e.g. EMPTY_RESPONSE),
        // without failing on non-standard error frames or 'Stream ended without finish_reason'.
        let empty_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": []
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(empty_chunk),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);

        let out: Vec<String> = antigravity_sse_to_openai_stream(s, "gemini-3.8-flash-high")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;

        let joined = out.join("");
        assert!(
            joined.contains("\"finish_reason\":\"stop\""),
            "Stream MUST emit finish_reason:stop: {}",
            joined
        );
        assert!(
            !joined.contains("\"code\":\"EMPTY_RESPONSE\""),
            "Stream must NOT emit non-standard error frame into OpenAI stream: {}",
            joined
        );
        assert!(
            joined.ends_with("data: [DONE]\n\n"),
            "Stream must end with [DONE]"
        );
    }

    #[tokio::test]
    async fn test_antigravity_sse_to_anthropic_stream_zero_content_emits_error_frame() {
        let empty_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": []
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(empty_chunk),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);

        let out: Vec<String> = antigravity_sse_to_anthropic_stream(s, "gemini-3.8-flash-high")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;

        let joined = out.join("");
        assert!(
            joined.contains("api_error"),
            "Anthropic stream must emit error event: {}",
            joined
        );
        assert!(
            joined.contains("returned a completed response with no content"),
            "Error message must indicate empty STOP: {}",
            joined
        );
    }

    #[tokio::test]
    async fn test_antigravity_sse_to_openai_stream_upstream_error_frame_does_not_panic() {
        let err_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "error": {
                    "code": 429,
                    "message": "Resource has been exhausted (e.g. check quota)."
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(err_chunk),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);

        let out: Vec<String> = antigravity_sse_to_openai_stream(s, "gemini-3.8-flash-high")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;

        let joined = out.join("");
        assert_eq!(
            joined, "data: [DONE]\n\n",
            "Error frame must be logged without panicking or creating fake choices"
        );
    }

    #[tokio::test]
    async fn test_antigravity_sse_to_anthropic_stream_upstream_error_frame_does_not_panic() {
        let err_chunk = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "error": {
                        "code": 500,
                        "message": "Internal error encountered."
                    }
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(err_chunk),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);

        let out: Vec<String> = antigravity_sse_to_anthropic_stream(s, "claude-sonnet-4-6")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;

        // Clean finish without panic
        assert!(out.is_empty() || out.iter().all(|s| s.is_empty() || s.starts_with("event:")));
    }

    #[tokio::test]
    async fn test_antigravity_sse_to_openai_stream_multiframe_tool_calls_stickiness() {
        // Frame 1: emits functionCall without finishReason
        let frame1 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{
                                "functionCall": {
                                    "name": "bash",
                                    "args": {
                                        "command": "ls"
                                    }
                                }
                            }]
                        }
                    }]
                }
            })
        );
        // Frame 2: terminal frame with empty parts and finishReason STOP
        let frame2 = format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": []
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        );
        let s = bytes_stream(vec![
            Bytes::from(frame1),
            Bytes::from(frame2),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);

        let out: Vec<String> = antigravity_sse_to_openai_stream(s, "gemini-3.8-flash-high")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;

        let joined = out.join("");
        // Must override Stop to tool_calls!
        assert!(
            joined.contains("\"finish_reason\":\"tool_calls\""),
            "Stream must stickily preserve tool_calls finish reason: {}",
            joined
        );
        assert!(
            !joined.contains("\"finish_reason\":\"stop\""),
            "Stream must NOT regress to stop when tool_calls were emitted: {}",
            joined
        );
        assert!(
            joined.ends_with("data: [DONE]\n\n"),
            "Stream must end with [DONE]"
        );
    }

    #[tokio::test]
    async fn test_antigravity_sse_to_openai_stream_abrupt_empty_eof_does_not_synthesize_stop() {
        // When upstream terminates abruptly without emitting ANY chunk (e.g. immediate EOF),
        // antigravity_sse_to_openai_stream must NOT synthesize a fake Stop chunk.
        // It must cleanly end with [DONE] so downstream knows zero output was generated.
        let s = bytes_stream(vec![]);

        let out: Vec<String> = antigravity_sse_to_openai_stream(s, "gemini-3.8-flash-high")
            .map(|r| String::from_utf8_lossy(&r.unwrap()).to_string())
            .collect()
            .await;

        let joined = out.join("");
        assert!(
            !joined.contains("\"finish_reason\":\"stop\""),
            "Must not synthesize fake stop chunk on empty stream: {}",
            joined
        );
        assert_eq!(joined, "data: [DONE]\n\n", "Must only contain [DONE]");
    }

    #[tokio::test]
    async fn test_telemetry_stream_accurate_tps_calculation() {
        use ponyllm_core::telemetry::{EventBus, EventCtx, MetricsProjection, StreamProjection};
        let metrics = Arc::new(MetricsCollector::new());
        let bus = Arc::new(EventBus::new(100));
        bus.add_projection(Arc::new(MetricsProjection::new(metrics.clone())));
        let stream_proj = Arc::new(StreamProjection::default());
        bus.add_projection(stream_proj.clone());

        let start = Instant::now();
        let ctx = StreamFailureContext {
            bus: bus.clone(),
            ctx: EventCtx::new("req-tps-1", "/v1/chat/completions", start),
            provider: "test-provider".to_string(),
            stages: Arc::new(Mutex::new(StageTimings::default())),
            request_snippet: None,
            estimated_prompt_tokens: 10,
            attempt_start: Some(start),
            key_pool: None,
            key_id: None,
            sentry: None,
        };

        // Two chunks containing real content: total 20 characters (~6-7 tokens)
        // With previous flawed bytes/3 heuristic, 400+ bytes wire SSE would produce ~140 tokens and inflated TPS > 2000.
        let chunk1 = Bytes::from_static(b"data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello world \"}}]}\n\n");
        let chunk2 = Bytes::from_static(b"data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"test message\"}}]}\n\n");
        let s = bytes_stream(vec![chunk1, chunk2]);

        let monitored = wrap_telemetry_stream(s, ctx);
        let _out: Vec<Bytes> = monitored.map(|r| r.unwrap()).collect().await;

        let node = stream_proj.node_for("test-provider");
        let snap = node.flow_snapshot();
        // Accurate token estimate: 24 chars / 3 = 8 tokens
        // Check that tps is within realistic LLM range, not thousands
        assert!(
            snap.tps < 300.0,
            "TPS should be reasonably bounded, got {}",
            snap.tps
        );
        assert_eq!(snap.stream_count, 1);
    }

    #[tokio::test]
    async fn test_verify_antigravity_stream_preamble_content_ready() {
        let comment = Bytes::from_static(b": keepalive\n\n");
        let content_chunk = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"text": "Hello world!"}]
                        }
                    }]
                }
            })
        ));
        let s = bytes_stream(vec![comment, content_chunk]);

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        match res {
            AntigravityPreambleResult::Ready { buffered, .. } => {
                assert_eq!(buffered.len(), 2);
            }
            other => panic!(
                "Expected Ready, got {:?}",
                match other {
                    AntigravityPreambleResult::TransientEmptyStop { .. } => "TransientEmptyStop",
                    AntigravityPreambleResult::DeterministicBlock { .. } => "DeterministicBlock",
                    AntigravityPreambleResult::AbruptTermination => "AbruptTermination",
                    _ => "Other",
                }
            ),
        }
    }

    #[tokio::test]
    async fn test_verify_antigravity_stream_preamble_thought_ready() {
        let thought_chunk = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"thought": true, "text": "Thinking..."}]
                        }
                    }]
                }
            })
        ));
        let s = bytes_stream(vec![thought_chunk]);

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        assert!(matches!(res, AntigravityPreambleResult::Ready { .. }));
    }

    #[tokio::test]
    async fn test_verify_antigravity_stream_preamble_tool_call_ready() {
        let tool_chunk = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{
                                "functionCall": {
                                    "name": "bash",
                                    "args": {"command": "ls"}
                                }
                            }]
                        }
                    }]
                }
            })
        ));
        let s = bytes_stream(vec![tool_chunk]);

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        assert!(matches!(res, AntigravityPreambleResult::Ready { .. }));
    }

    #[tokio::test]
    async fn test_verify_antigravity_stream_preamble_empty_stop() {
        let ping = Bytes::from_static(b": ping\n\n");
        let empty_stop = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": []
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        ));
        let s = bytes_stream(vec![ping, empty_stop]);

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        assert!(matches!(
            res,
            AntigravityPreambleResult::TransientEmptyStop { .. }
        ));
    }

    #[tokio::test]
    async fn test_verify_antigravity_stream_preamble_safety_block() {
        let safety_chunk = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "promptFeedback": {
                        "blockReason": "SAFETY"
                    }
                }
            })
        ));
        let s = bytes_stream(vec![safety_chunk]);

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        match res {
            AntigravityPreambleResult::DeterministicBlock { reason } => {
                assert!(reason.contains("safety block"));
            }
            _ => panic!("Expected DeterministicBlock"),
        }
    }

    #[tokio::test]
    async fn test_verify_preamble_keepalive_burst_does_not_commit_zero_content() {
        // Regression: a warm-up burst of keepalive comments must not consume the
        // preamble frame budget. 10 pings + late empty STOP must be classified as
        // TransientEmptyStop (retryable), never Ready-then-leak to the client.
        let mut chunks: Vec<Bytes> = (0..10)
            .map(|i| Bytes::from(format!(": keepalive {}\n\n", i)))
            .collect();
        chunks.push(Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {"role": "model", "parts": []},
                        "finishReason": "STOP"
                    }]
                }
            })
        )));
        let s = bytes_stream(chunks);

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        assert!(
            matches!(res, AntigravityPreambleResult::TransientEmptyStop { .. }),
            "keepalive burst followed by empty STOP must stay retryable"
        );
    }

    #[tokio::test]
    async fn test_verify_preamble_role_only_frames_do_not_consume_budget() {
        // Role-only candidate frames (no parts, no finishReason) are not
        // significant: several of them followed by an empty STOP must remain
        // retryable instead of tripping the max_frames Ready valve.
        let role_frame = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {"role": "model", "parts": []}
                    }]
                }
            })
        ));
        let empty_stop = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {"role": "model", "parts": []},
                        "finishReason": "STOP"
                    }]
                }
            })
        ));
        let s = bytes_stream(
            vec![role_frame; 10]
                .into_iter()
                .chain(std::iter::once(empty_stop))
                .collect(),
        );

        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");

        assert!(matches!(
            res,
            AntigravityPreambleResult::TransientEmptyStop { .. }
        ));
    }

    #[tokio::test]
    async fn test_verify_preamble_overall_deadline_returns_ready() {
        // A stream that never yields must hit the overall preamble deadline and
        // return Ready (best-effort commit), not stall the request forever.
        let s = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
        let res = verify_antigravity_stream_preamble_with_deadline(
            s,
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(80),
        )
        .await
        .expect("verification should succeed");

        assert!(matches!(res, AntigravityPreambleResult::Ready { .. }));
    }

    #[test]
    fn test_empty_stop_retry_delay_bounds() {
        // 1-based attempt schedule: 250ms doubling to a 2s cap, jitter ±25%.
        let first = empty_stop_retry_delay(1);
        assert!(
            first >= std::time::Duration::from_millis(187)
                && first <= std::time::Duration::from_millis(313),
            "first retry delay out of jitter band: {:?}",
            first
        );
        for attempt in 4..=8 {
            let d = empty_stop_retry_delay(attempt);
            assert!(
                d >= std::time::Duration::from_millis(1500)
                    && d <= std::time::Duration::from_millis(2500),
                "capped delay out of jitter band at attempt {}: {:?}",
                attempt,
                d
            );
        }
    }

    #[tokio::test]
    async fn test_empty_stop_shape_signature_only_trailer() {
        // R1: the 9-27 signature+empty-text trailer frame must attribute as
        // signature_only with STOP finish reason.
        let sig = "EuEPCt4PAWkUfRMe4SUd9Ovje+TUqfLoMnsCrqfB9pRCtFqiiDYogBZeYoFeqmEKDiq";
        let trailer = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"thoughtSignature": sig, "text": ""}]
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        ));
        let s = bytes_stream(vec![trailer]);
        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");
        match res {
            AntigravityPreambleResult::TransientEmptyStop { shape, .. } => {
                assert_eq!(shape.finish_reason.as_deref(), Some("STOP"));
                assert!(
                    shape.signature_only,
                    "bare signature trailer must flag signature_only"
                );
                assert_eq!(shape.skipped_frames, 0);
            }
            _ => panic!("Expected TransientEmptyStop"),
        }
    }

    #[tokio::test]
    async fn test_empty_stop_shape_warmup_frames_accumulation() {
        // Multi-frame warmup: 1 role-only + 1 usage-only followed by signature trailer + STOP
        let role_only = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": { "role": "model", "parts": [] }
                    }]
                }
            })
        ));
        let usage_only = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "usageMetadata": { "promptTokenCount": 10 }
                }
            })
        ));
        let sig_stop = Bytes::from(format!(
            "data: {}\n\n",
            serde_json::json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"thoughtSignature": "xyz123", "text": ""}]
                        },
                        "finishReason": "STOP"
                    }]
                }
            })
        ));
        let s = bytes_stream(vec![role_only, usage_only, sig_stop]);
        let res = verify_antigravity_stream_preamble(s, std::time::Duration::from_secs(1))
            .await
            .expect("verification should succeed");
        match res {
            AntigravityPreambleResult::TransientEmptyStop { shape, .. } => {
                assert_eq!(shape.finish_reason.as_deref(), Some("STOP"));
                assert!(shape.signature_only);
                assert!(shape.had_usage, "must record usage seen during warmup");
                assert_eq!(shape.skipped_frames, 2, "must accumulate 2 warmup frames");
            }
            _ => panic!("Expected TransientEmptyStop"),
        }
    }

    #[test]
    fn test_redact_part_for_log_truncates_signature() {
        // R1: ~2KB thoughtSignature must not reach logs verbatim.
        let long_sig = "x".repeat(2048);
        let part = serde_json::json!({"thoughtSignature": long_sig, "text": ""});
        let redacted = redact_part_for_log(&part);
        let sig = redacted
            .get("thoughtSignature")
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(
            sig.len() < 64,
            "signature must be truncated, got {} chars",
            sig.len()
        );
        assert!(
            sig.contains("2048"),
            "truncated form must keep original length, got {sig}"
        );
        // Parts without a signature pass through untouched.
        let plain = serde_json::json!({"text": "hello"});
        assert_eq!(redact_part_for_log(&plain), plain);
    }

    #[test]
    fn test_is_transient_empty_stop_error_classification() {
        assert!(is_transient_empty_stop_error(
            "Antigravity stream completed with zero text and zero tool calls (transient empty STOP)"
        ));
        assert!(!is_transient_empty_stop_error(
            "Antigravity stream error frame: quota exceeded"
        ));
        assert!(!is_transient_empty_stop_error(
            "Antigravity SSE stream stalled: 15s chunk timeout exceeded"
        ));
    }

    #[tokio::test]
    async fn test_stall_guard_passes_chunks_faster_than_idle() {
        let s = bytes_stream(vec![
            Bytes::from_static(b"data: a\n\n"),
            Bytes::from_static(b"data: b\n\n"),
            Bytes::from_static(b"data: [DONE]\n\n"),
        ]);
        let guarded = stall_guard(s, std::time::Duration::from_secs(5));
        let out: Vec<Result<Bytes, StallError>> = guarded.collect().await;
        assert_eq!(out.len(), 3, "all chunks pass through");
        for item in &out {
            assert!(item.is_ok(), "no stall on a healthy stream");
        }
    }

    #[tokio::test]
    async fn test_stall_guard_trips_on_silence() {
        // One chunk, then silence longer than the idle budget.
        let s = futures_util::stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from_static(
            b"data: a\n\n",
        ))])
        .chain(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
        let guarded = stall_guard(s, std::time::Duration::from_millis(50));
        let mut out = Vec::new();
        let mut it = std::pin::pin!(guarded);
        // Pull with a cap so a broken watchdog cannot hang the test forever.
        for _ in 0..4 {
            match tokio::time::timeout(std::time::Duration::from_millis(500), it.next()).await {
                Ok(Some(item)) => out.push(item),
                _ => break,
            }
        }
        assert!(
            out.iter()
                .any(|r| matches!(r, Err(StallError::Stall { .. }))),
            "silence must trip the stall watchdog: {:?}",
            out
        );
    }

    #[tokio::test]
    async fn test_stall_guard_normalizes_transport_error() {
        let s = futures_util::stream::iter(vec![Err::<Bytes, std::io::Error>(
            std::io::Error::other("error decoding response body"),
        )]);
        let guarded = stall_guard(s, std::time::Duration::from_secs(5));
        let out: Vec<Result<Bytes, StallError>> = guarded.collect().await;
        assert_eq!(out.len(), 1);
        match &out[0] {
            Err(StallError::Transport(detail)) => {
                assert!(
                    detail.contains("error decoding response body"),
                    "detail: {detail}"
                );
            }
            other => panic!("expected Transport error, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_stream_timeout_tag() {
        // Tail-stall wording wins.
        assert_eq!(
            classify_stream_timeout_tag(
                "upstream stream stalled after 120s without bytes",
                130_000
            ),
            "tail-stall"
        );
        assert_eq!(
            classify_stream_timeout_tag("upstream stream stalled after 120s without bytes", 90_000),
            "tail-stall"
        );
        // TTFB guard.
        assert_eq!(
            classify_stream_timeout_tag(
                "upstream TTFB timeout after 15s (no response headers)",
                16_000
            ),
            "ttfb-timeout"
        );
        // Vercel 120s hard-cap suspect: body decode error + ~120s elapsed.
        assert_eq!(
            classify_stream_timeout_tag(
                "upstream transport error: error decoding response body",
                120_002
            ),
            "total-budget-120s-suspect"
        );
        assert_eq!(
            classify_stream_timeout_tag(
                "upstream transport error: error decoding response body",
                123_900
            ),
            "total-budget-120s-suspect"
        );
        // Gateway total budget (20 min default) kill.
        assert_eq!(
            classify_stream_timeout_tag(
                "upstream transport error: error decoding response body",
                1_200_003
            ),
            "total-budget"
        );
        // Plain transport at other latencies stays transport.
        assert_eq!(
            classify_stream_timeout_tag(
                "upstream transport error: error decoding response body",
                5_000
            ),
            "transport"
        );
        assert_eq!(
            classify_stream_timeout_tag("connection reset", 120_000),
            "transport"
        );
    }

    #[tokio::test]
    async fn test_downstream_heartbeat_guard_injects_ping_during_silence() {
        // Stream emits one chunk, then stays silent for 60ms, then emits another chunk.
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(10);
        let s = tokio_stream::wrappers::ReceiverStream::new(rx);

        tokio::spawn(async move {
            let _ = tx.send(Ok(Bytes::from_static(b"data: first\n\n"))).await;
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            let _ = tx.send(Ok(Bytes::from_static(b"data: second\n\n"))).await;
        });

        // Heartbeat interval 20ms: during the 60ms silence, ~2 pings should be emitted.
        let guarded = downstream_heartbeat_guard(s, std::time::Duration::from_millis(20));
        let mut it = std::pin::pin!(guarded);

        let mut collected = Vec::new();
        while let Ok(Some(item)) =
            tokio::time::timeout(std::time::Duration::from_millis(150), it.next()).await
        {
            let b = item.expect("stream item should be ok");
            let is_second = b == Bytes::from_static(b"data: second\n\n");
            collected.push(b);
            if is_second {
                break;
            }
        }

        assert!(
            collected.len() >= 3,
            "expected first chunk, at least one ping, and second chunk; got: {:?}",
            collected
        );
        assert_eq!(collected[0], Bytes::from_static(b"data: first\n\n"));
        assert!(
            collected
                .iter()
                .any(|b| b == &Bytes::from_static(b": ping\n")),
            "must contain SSE comment ping"
        );
        assert_eq!(
            *collected.last().unwrap(),
            Bytes::from_static(b"data: second\n\n")
        );
    }

    #[tokio::test]
    async fn test_stall_error_to_sse_formats_protocol_frames() {
        for (endpoint, expected_substrings) in [
            (
                "/v1/chat/completions",
                vec!["\"code\":\"upstream_stall\"", "data: [DONE]\n\n"],
            ),
            (
                "/v1/messages",
                vec!["event: error\n", "\"type\":\"overloaded_error\""],
            ),
            (
                "/v1/responses",
                vec!["event: response.failed\n", "\"code\":\"upstream_stall\""],
            ),
        ] {
            let s = futures_util::stream::iter(vec![
                Ok::<Bytes, StallError>(Bytes::from_static(b"data: hello\n\n")),
                Err(StallError::Stall {
                    idle: std::time::Duration::from_secs(120),
                }),
            ]);
            let out: Vec<Result<Bytes, StallError>> =
                stall_error_to_sse(s, endpoint).collect().await;
            assert_eq!(
                out.len(),
                2,
                "expected data + SSE error frame for {endpoint}"
            );
            assert!(
                out.iter().all(|r| r.is_ok()),
                "stall error must not yield Err for {endpoint}"
            );
            let frame = String::from_utf8_lossy(out[1].as_ref().unwrap()).to_string();
            for sub in expected_substrings {
                assert!(
                    frame.contains(sub),
                    "expected {sub:?} in {frame:?} for {endpoint}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_stall_error_to_sse_passes_through_non_stall_errors() {
        let s = futures_util::stream::iter(vec![Err::<Bytes, StallError>(
            StallError::Transport("connection reset".to_string()),
        )]);
        let out: Vec<Result<Bytes, StallError>> =
            stall_error_to_sse(s, "/v1/chat/completions").collect().await;
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(StallError::Transport(_))));
    }
}
