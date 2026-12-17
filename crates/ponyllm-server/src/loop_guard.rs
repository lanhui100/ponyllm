//! Streaming repetition loop guard (P1-2).
//!
//! Detects degenerate reasoning or text repetition loops in live SSE streams
//! (inspired by magpie's sliding-window + distinct-char + exact-cycle detector)
//! and terminates the stream cleanly with a protocol-valid terminal frame while
//! dropping the upstream connection to stop wasting tokens.

use bytes::Bytes;
use futures_util::Stream;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Sliding window size in Unicode scalar values (`char`).
pub const LOOP_WINDOW_CHARS: usize = 256;
/// Distinct-character threshold below which a periodic cycle is flagged.
pub const LOOP_MAX_DISTINCT_CHARS: usize = 24;
/// Minimum cycle period (in chars).
pub const LOOP_MIN_PERIOD: usize = 1;
/// Maximum cycle period (in chars).
pub const LOOP_MAX_PERIOD: usize = 64;
/// Minimum consecutive repeats required to flag a cycle.
pub const LOOP_MIN_REPEATS: usize = 4;
/// Minimum trailing characters covered by the repeating cycle.
pub const LOOP_MIN_COVERAGE: usize = 160;
/// Check stride: run full cycle scan at most once every N pushed chars to prevent
/// CPU amplification from 1-char SSE delta floods.
const CHECK_STRIDE_CHARS: usize = 16;
/// Maximum bytes carried in the cross-chunk partial line scratch buffer.
const MAX_LINE_CARRY_BYTES: usize = 8 * 1024;
/// Maximum single SSE `data:` line length parsed into JSON for loop detection.
const MAX_INSPECT_LINE_BYTES: usize = 64 * 1024;
/// Maximum bytes retained for echoed `id`/`model` metadata in synthetic terminal frames.
const MAX_METADATA_BYTES: usize = 256;

/// Which channel tripped the repetition detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopChannel {
    Reasoning,
    Text,
}

/// Diagnostic details when a repetition loop is detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopDetection {
    pub channel: LoopChannel,
    pub period: usize,
    pub repeats: usize,
    pub distinct_chars: usize,
}

/// Detected downstream SSE wire protocol used to synthesize a clean terminal frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireProtocol {
    Unknown,
    OpenAiChat,
    AnthropicMessages,
    OpenAiResponses,
}

/// Returns true if a character is a benign structural/formatting separator
/// (whitespace, Markdown divider, ASCII table border) that should not trigger
/// repetition detection on its own.
fn is_benign_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '=' | '_' | '*' | '#' | '|' | '.' | '/' | '~' | '+')
}

/// Truncate a string to at most `max_bytes` on a valid UTF-8 char boundary.
fn cap_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Single-channel sliding-window repetition detector (O(1) memory, zero heap
/// allocations per check, strided evaluation to prevent CPU amplification).
#[derive(Debug, Default)]
pub struct ChannelLoopDetector {
    window: VecDeque<char>,
    chars_since_check: usize,
}

impl ChannelLoopDetector {
    pub fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(LOOP_WINDOW_CHARS),
            chars_since_check: 0,
        }
    }

    /// Push new delta text into the sliding window and evaluate for a repetition loop.
    pub fn push(&mut self, text: &str, channel: LoopChannel) -> Option<LoopDetection> {
        if text.is_empty() {
            return None;
        }

        // DoS guard: if a single delta exceeds the window by a wide margin,
        // only the trailing LOOP_WINDOW_CHARS characters can remain in the window.
        if text.len() > LOOP_WINDOW_CHARS * 4 {
            let mut tail: Vec<char> = text.chars().rev().take(LOOP_WINDOW_CHARS).collect();
            tail.reverse();
            let pushed = tail.len();
            if pushed >= LOOP_WINDOW_CHARS {
                self.window.clear();
            }
            for ch in tail {
                if self.window.len() == LOOP_WINDOW_CHARS {
                    self.window.pop_front();
                }
                self.window.push_back(ch);
            }
            self.chars_since_check = self.chars_since_check.saturating_add(pushed);
        } else {
            let mut pushed = 0usize;
            for ch in text.chars() {
                if self.window.len() == LOOP_WINDOW_CHARS {
                    self.window.pop_front();
                }
                self.window.push_back(ch);
                pushed += 1;
            }
            self.chars_since_check = self.chars_since_check.saturating_add(pushed);
        }

        if self.window.len() < LOOP_WINDOW_CHARS {
            return None;
        }
        if self.chars_since_check < CHECK_STRIDE_CHARS {
            return None;
        }
        self.chars_since_check = 0;

        // Copy window into a stack array (no heap allocation).
        let mut buf = ['\0'; LOOP_WINDOW_CHARS];
        for (dst, &src) in buf.iter_mut().zip(self.window.iter()) {
            *dst = src;
        }

        // Count distinct chars on a stack copy.
        let mut sorted = buf;
        sorted.sort_unstable();
        let mut distinct = 1usize;
        for i in 1..LOOP_WINDOW_CHARS {
            if sorted[i] != sorted[i - 1] {
                distinct += 1;
            }
        }

        // Scan candidate cycle periods from smallest to largest.
        for period in LOOP_MIN_PERIOD..=LOOP_MAX_PERIOD {
            let mut matched_tail = period;
            let mut idx = LOOP_WINDOW_CHARS - 1;
            while idx >= period && buf[idx] == buf[idx - period] {
                matched_tail += 1;
                if idx == period {
                    break;
                }
                idx -= 1;
            }
            let repeats = matched_tail / period;
            let min_cov = if period == 1 { 192 } else { LOOP_MIN_COVERAGE };
            if repeats < LOOP_MIN_REPEATS || matched_tail < min_cov {
                continue;
            }

            // Require at least one non-separator char in the repeating unit so
            // Markdown tables, indentation, or ASCII rules never false-positive.
            let unit = &buf[LOOP_WINDOW_CHARS - period..];
            if unit.iter().all(|&c| is_benign_separator(c)) {
                continue;
            }

            // Flag when either low-entropy (`distinct <= 24`) OR high-repeat exact cycle
            // (covers CJK sentences whose distinct character count can exceed 24).
            if distinct <= LOOP_MAX_DISTINCT_CHARS || repeats >= 5 {
                return Some(LoopDetection {
                    channel,
                    period,
                    repeats,
                    distinct_chars: distinct,
                });
            }
        }

        None
    }
}

/// Dual-channel (reasoning + text) loop detector with SSE wire-protocol sniffing.
#[derive(Debug)]
pub struct DualChannelLoopDetector {
    reasoning: ChannelLoopDetector,
    text: ChannelLoopDetector,
    protocol: WireProtocol,
    last_chat_id: Option<String>,
    last_chat_model: Option<String>,
    last_anthropic_index: u64,
    line_carry: Vec<u8>,
}

impl Default for DualChannelLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl DualChannelLoopDetector {
    pub fn new() -> Self {
        Self {
            reasoning: ChannelLoopDetector::new(),
            text: ChannelLoopDetector::new(),
            protocol: WireProtocol::Unknown,
            last_chat_id: None,
            last_chat_model: None,
            last_anthropic_index: 0,
            line_carry: Vec::new(),
        }
    }

    /// Feed a raw outgoing SSE chunk and return `Some(LoopDetection)` if either
    /// reasoning or text channel entered a repetition loop.
    pub fn inspect_sse_bytes(&mut self, chunk: &[u8]) -> Option<LoopDetection> {
        let mut combined = Vec::new();
        let data: &[u8] = if self.line_carry.is_empty() {
            chunk
        } else {
            combined.extend_from_slice(&self.line_carry);
            combined.extend_from_slice(chunk);
            self.line_carry.clear();
            &combined
        };

        let mut start = 0usize;
        for (i, &b) in data.iter().enumerate() {
            if b == b'\n' {
                let line = &data[start..i];
                start = i + 1;
                if let Some(det) = self.inspect_line(line) {
                    return Some(det);
                }
            }
        }

        if start < data.len() {
            let tail = &data[start..];
            if tail.len() <= MAX_LINE_CARRY_BYTES {
                self.line_carry.extend_from_slice(tail);
            }
        }
        None
    }

    fn inspect_line(&mut self, raw_line: &[u8]) -> Option<LoopDetection> {
        if raw_line.len() > MAX_INSPECT_LINE_BYTES {
            return None;
        }
        let Ok(line) = std::str::from_utf8(raw_line) else {
            return None;
        };
        let line = line.strip_suffix('\r').unwrap_or(line).trim();
        let Some(data_str) = line.strip_prefix("data:") else {
            return None;
        };
        let data_str = data_str.trim();
        if data_str.is_empty() || data_str == "[DONE]" {
            return None;
        }
        let Ok(val) = serde_json::from_str::<Value>(data_str) else {
            return None;
        };
        let Some(obj) = val.as_object() else {
            return None;
        };

        // 1. OpenAI Chat Completions SSE
        if let Some(choices) = obj.get("choices").and_then(|c| c.as_array()) {
            self.protocol = WireProtocol::OpenAiChat;
            if self.last_chat_id.is_none() {
                if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                    self.last_chat_id = Some(cap_utf8(id, MAX_METADATA_BYTES));
                }
            }
            if self.last_chat_model.is_none() {
                if let Some(m) = obj.get("model").and_then(|v| v.as_str()) {
                    self.last_chat_model = Some(cap_utf8(m, MAX_METADATA_BYTES));
                }
            }
            for ch in choices {
                let Some(delta) = ch.get("delta").and_then(|d| d.as_object()) else {
                    continue;
                };
                // Never inspect tool_calls JSON fragments.
                if let Some(rc) = delta.get("reasoning_content").and_then(|s| s.as_str()) {
                    if let Some(det) = self.reasoning.push(rc, LoopChannel::Reasoning) {
                        return Some(det);
                    }
                }
                if let Some(c) = delta.get("content").and_then(|s| s.as_str()) {
                    if let Some(det) = self.text.push(c, LoopChannel::Text) {
                        return Some(det);
                    }
                }
            }
            return None;
        }

        // 2. Anthropic Messages SSE
        if let Some(ev_type) = obj.get("type").and_then(|v| v.as_str()) {
            if ev_type == "content_block_delta" {
                self.protocol = WireProtocol::AnthropicMessages;
                if let Some(idx) = obj.get("index").and_then(|v| v.as_u64()) {
                    self.last_anthropic_index = idx;
                }
                if let Some(delta) = obj.get("delta").and_then(|d| d.as_object()) {
                    let dtype = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if dtype == "thinking_delta" {
                        if let Some(t) = delta.get("thinking").and_then(|s| s.as_str()) {
                            return self.reasoning.push(t, LoopChannel::Reasoning);
                        }
                    } else if dtype == "text_delta" {
                        if let Some(t) = delta.get("text").and_then(|s| s.as_str()) {
                            return self.text.push(t, LoopChannel::Text);
                        }
                    }
                }
                return None;
            }

            // 3. OpenAI Responses SSE
            if ev_type == "response.created" || ev_type == "response.in_progress" {
                self.protocol = WireProtocol::OpenAiResponses;
                if let Some(resp) = obj.get("response").and_then(|r| r.as_object()) {
                    if self.last_chat_id.is_none() {
                        if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                            self.last_chat_id = Some(cap_utf8(id, MAX_METADATA_BYTES));
                        }
                    }
                    if self.last_chat_model.is_none() {
                        if let Some(m) = resp.get("model").and_then(|v| v.as_str()) {
                            self.last_chat_model = Some(cap_utf8(m, MAX_METADATA_BYTES));
                        }
                    }
                }
                return None;
            }
            if ev_type == "response.reasoning_text.delta"
                || ev_type == "response.reasoning_summary_text.delta"
            {
                self.protocol = WireProtocol::OpenAiResponses;
                if let Some(d) = obj.get("delta").and_then(|s| s.as_str()) {
                    return self.reasoning.push(d, LoopChannel::Reasoning);
                }
                return None;
            }
            if ev_type == "response.output_text.delta" || ev_type == "response.text.delta" {
                self.protocol = WireProtocol::OpenAiResponses;
                if let Some(d) = obj.get("delta").and_then(|s| s.as_str()) {
                    return self.text.push(d, LoopChannel::Text);
                }
                return None;
            }
        }

        None
    }

    /// Build a protocol-valid terminal SSE payload when cutting off a looping stream.
    /// Prefixes `\n\n` when needed so the terminal event always begins on a clean SSE
    /// frame boundary even if the last upstream chunk did not end with a blank line.
    pub fn build_terminal_sse(&self, ensure_frame_boundary: bool) -> Option<Bytes> {
        let prefix = if ensure_frame_boundary { "\n\n" } else { "" };
        match self.protocol {
            WireProtocol::OpenAiChat => {
                let id = self.last_chat_id.as_deref().unwrap_or("chatcmpl-loop-guard");
                let model = self.last_chat_model.as_deref().unwrap_or("");
                let payload = json!({
                    "id": id,
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "length"
                    }]
                });
                Some(Bytes::from(format!(
                    "{prefix}data: {payload}\n\ndata: [DONE]\n\n"
                )))
            }
            WireProtocol::AnthropicMessages => {
                let idx = self.last_anthropic_index;
                let s = format!(
                    "{prefix}event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{idx}}}\n\n\
                     event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":0}}}}\n\n\
                     event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                );
                Some(Bytes::from(s))
            }
            WireProtocol::OpenAiResponses => {
                let id = self.last_chat_id.as_deref().unwrap_or("resp_loop_guard");
                let model = self.last_chat_model.as_deref().unwrap_or("");
                let payload = json!({
                    "type": "response.incomplete",
                    "response": {
                        "id": id,
                        "object": "response",
                        "created_at": 0,
                        "status": "incomplete",
                        "model": model,
                        "output": [],
                        "error": null,
                        "incomplete_details": {
                            "reason": "max_output_tokens"
                        }
                    }
                });
                Some(Bytes::from(format!(
                    "{prefix}event: response.incomplete\ndata: {payload}\n\n"
                )))
            }
            WireProtocol::Unknown => None,
        }
    }
}

/// Stream wrapper that guards downstream SSE byte streams against degenerate
/// repetition loops. When a loop is detected, the tripping chunk is still flushed
/// intact (preserving split-chunk SSE framing), the inner upstream stream is
/// immediately dropped to stop token burn, and a protocol-valid terminal SSE frame
/// is yielded on the next poll.
pub struct LoopGuardStream<S> {
    inner: Option<S>,
    detector: DualChannelLoopDetector,
    pending_terminal: Option<Bytes>,
}

impl<S> LoopGuardStream<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner: Some(inner),
            detector: DualChannelLoopDetector::new(),
            pending_terminal: None,
        }
    }
}

impl<S, E> Stream for LoopGuardStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(term) = self.pending_terminal.take() {
            return Poll::Ready(Some(Ok(term)));
        }
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match Pin::new(inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(det) = self.detector.inspect_sse_bytes(&chunk) {
                    tracing::warn!(
                        channel = ?det.channel,
                        period = det.period,
                        repeats = det.repeats,
                        distinct_chars = det.distinct_chars,
                        "streaming repetition loop detected; terminating stream cleanly"
                    );
                    // Drop the upstream stream immediately to stop token burn,
                    // flush `chunk` so any split SSE line finishes cleanly, and
                    // queue the protocol-valid terminal frame for the next poll.
                    self.inner = None;
                    let needs_boundary = !chunk.ends_with(b"\n\n");
                    self.pending_terminal = self.detector.build_terminal_sse(needs_boundary);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => {
                self.inner = None;
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                self.inner = None;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Wrap an outgoing SSE byte stream with the dual-channel repetition loop guard.
pub fn loop_guard_stream<S, E>(stream: S) -> LoopGuardStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    LoopGuardStream::new(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[test]
    fn detects_english_reasoning_repetition_loop() {
        let mut det = ChannelLoopDetector::new();
        let phrase = "Wait, let me reconsider this step. ";
        let mut triggered = None;
        for _ in 0..12 {
            if let Some(d) = det.push(phrase, LoopChannel::Reasoning) {
                triggered = Some(d);
                break;
            }
        }
        let d = triggered.expect("should detect English repetition loop");
        assert_eq!(d.channel, LoopChannel::Reasoning);
        assert_eq!(d.period, phrase.chars().count());
        assert!(d.repeats >= LOOP_MIN_REPEATS);
    }

    #[test]
    fn detects_cjk_repetition_loop() {
        let mut det = ChannelLoopDetector::new();
        let phrase = "让我重新仔细检查一下这个问题的每一个细节。";
        let mut triggered = None;
        for _ in 0..20 {
            if let Some(d) = det.push(phrase, LoopChannel::Text) {
                triggered = Some(d);
                break;
            }
        }
        assert!(triggered.is_some(), "should detect CJK repetition loop");
    }

    #[test]
    fn does_not_false_positive_on_markdown_tables_or_normal_prose() {
        let mut det = ChannelLoopDetector::new();
        let separator = "| ---- | ---- | ---- | ---- |\n".repeat(20);
        assert!(det.push(&separator, LoopChannel::Text).is_none());

        let prose = "The quick brown fox jumps over the lazy dog while exploring diverse algorithmic patterns across distributed systems, networking protocols, compilers, databases, and observability pipelines. Each paragraph introduces distinct vocabulary, numbers 1234567890, and structural variation so entropy stays high throughout the response.";
        assert!(det.push(prose, LoopChannel::Text).is_none());
    }

    #[tokio::test]
    async fn loop_guard_stream_cuts_off_openai_sse_and_emits_terminal_done() {
        let phrase = "Wait, let me check again. ";
        let mut chunks: Vec<Result<Bytes, std::io::Error>> = Vec::new();
        for _ in 0..20 {
            let line = format!(
                "data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"demo\",\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_content\":\"{}\"}}}}]}}\n\n",
                phrase
            );
            chunks.push(Ok(Bytes::from(line)));
        }
        let stream = futures_util::stream::iter(chunks);
        let guarded = loop_guard_stream(stream);
        let collected: Vec<Bytes> = guarded.map(|r| r.unwrap()).collect().await;

        assert!(
            collected.len() < 20,
            "stream should terminate early before all 20 chunks (got {})",
            collected.len()
        );
        let last = std::str::from_utf8(collected.last().unwrap()).unwrap();
        assert!(last.contains("\"finish_reason\":\"length\""));
        assert!(last.contains("data: [DONE]"));
    }

    #[tokio::test]
    async fn loop_guard_stream_preserves_mid_line_split_sse_framing_on_cutoff() {
        let phrase = "Wait, let me check again. ";
        let mut chunks: Vec<Result<Bytes, std::io::Error>> = Vec::new();
        for _ in 0..20 {
            let line = format!(
                "data: {{\"id\":\"chatcmpl-split\",\"object\":\"chat.completion.chunk\",\"model\":\"demo\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                phrase
            );
            let mid = line.len() / 2;
            chunks.push(Ok(Bytes::from(line[..mid].to_string())));
            chunks.push(Ok(Bytes::from(line[mid..].to_string())));
        }
        let guarded = loop_guard_stream(futures_util::stream::iter(chunks));
        let all_bytes: Vec<u8> = guarded
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|b| b.to_vec())
            .collect();
        let full = std::str::from_utf8(&all_bytes).unwrap();
        // Every non-[DONE] `data:` line must be valid JSON (no mid-line corruption).
        for line in full.lines() {
            if let Some(payload) = line.strip_prefix("data: ") {
                if payload != "[DONE]" {
                    serde_json::from_str::<Value>(payload)
                        .expect("every emitted SSE data line must remain valid JSON");
                }
            }
        }
        assert!(full.contains("\"finish_reason\":\"length\""));
        assert!(full.contains("data: [DONE]"));
    }

    #[tokio::test]
    async fn loop_guard_stream_cuts_off_anthropic_sse_with_valid_stop_events() {
        let phrase = "Let me rethink that! ";
        let mut chunks: Vec<Result<Bytes, std::io::Error>> = Vec::new();
        for _ in 0..25 {
            let line = format!(
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"{}\"}}}}\n\n",
                phrase
            );
            chunks.push(Ok(Bytes::from(line)));
        }
        let guarded = loop_guard_stream(futures_util::stream::iter(chunks));
        let collected: Vec<Bytes> = guarded.map(|r| r.unwrap()).collect().await;
        assert!(collected.len() < 25);
        let last = std::str::from_utf8(collected.last().unwrap()).unwrap();
        assert!(last.contains("content_block_stop"));
        assert!(last.contains("\"index\":1"));
        assert!(last.contains("message_stop"));
    }

    #[tokio::test]
    async fn loop_guard_stream_cuts_off_responses_sse_with_valid_schema() {
        let phrase = "Let me double check that. ";
        let mut chunks: Vec<Result<Bytes, std::io::Error>> = Vec::new();
        chunks.push(Ok(Bytes::from(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_123\",\"model\":\"gpt-5\"}}\n\n",
        )));
        for _ in 0..25 {
            let line = format!(
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}\n\n",
                phrase
            );
            chunks.push(Ok(Bytes::from(line)));
        }
        let guarded = loop_guard_stream(futures_util::stream::iter(chunks));
        let collected: Vec<Bytes> = guarded.map(|r| r.unwrap()).collect().await;
        assert!(collected.len() < 26);
        let last = std::str::from_utf8(collected.last().unwrap()).unwrap();
        let data_line = last
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("terminal responses frame must contain data line");
        let parsed: Value = serde_json::from_str(data_line).expect("valid JSON");
        assert_eq!(parsed["type"], "response.incomplete");
        assert_eq!(parsed["response"]["id"], "resp_123");
        assert_eq!(parsed["response"]["object"], "response");
        assert_eq!(parsed["response"]["status"], "incomplete");
        assert_eq!(parsed["response"]["model"], "gpt-5");
        assert_eq!(
            parsed["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );
    }

    #[tokio::test]
    async fn loop_guard_caps_oversized_metadata_and_handles_huge_deltas() {
        let huge_id = "x".repeat(4096);
        let mut det = DualChannelLoopDetector::new();
        let chunk = format!(
            "data: {{\"id\":\"{}\",\"model\":\"{}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"hello\"}}}}]}}\n\n",
            huge_id, huge_id
        );
        det.inspect_sse_bytes(chunk.as_bytes());
        assert!(det.last_chat_id.as_ref().unwrap().len() <= MAX_METADATA_BYTES);
        assert!(det.last_chat_model.as_ref().unwrap().len() <= MAX_METADATA_BYTES);

        // Huge single delta still detects loop in bounded time.
        let mut ch = ChannelLoopDetector::new();
        let huge_loop = "Repeat this! ".repeat(500);
        assert!(ch.push(&huge_loop, LoopChannel::Text).is_some());
    }

    #[tokio::test]
    async fn loop_guard_ignores_tool_call_argument_deltas() {
        // Large repetitive JSON tool_calls should NOT trigger loop guard.
        let mut chunks: Vec<Result<Bytes, std::io::Error>> = Vec::new();
        for _ in 0..30 {
            let line = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"k\\\":\\\"val\\\"},\"}}]}}]}\n\n";
            chunks.push(Ok(Bytes::from(line)));
        }
        let guarded = loop_guard_stream(futures_util::stream::iter(chunks));
        let collected: Vec<Bytes> = guarded.map(|r| r.unwrap()).collect().await;
        assert_eq!(collected.len(), 30, "tool_calls deltas must not be interrupted");
    }
}
