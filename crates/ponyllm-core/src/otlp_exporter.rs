//! Standard OpenTelemetry (OTLP/HTTP JSON) asynchronous batched trace exporter
//! with dual-watermark backpressure (`soft_watermark` + `hard_watermark`).
//!
//! Plugs directly into [`EventBus`] via the [`Projection`] trait so terminal
//! gateway lifecycle events (`RequestCompleted`, `RequestFailed`,
//! `StreamCompleted`, `StreamFailed`, `StreamCancelled`) are converted into
//! OTLP `ExportTraceServiceRequest` (`resourceSpans` -> `scopeSpans` -> `spans`)
//! carrying `gen_ai.*` semantic attributes without ever blocking the inference
//! hot path.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::telemetry::event::{EventEnvelope, GatewayEvent, Projection};

fn default_otlp_endpoint() -> String {
    "http://127.0.0.1:4318/v1/traces".to_string()
}

fn default_otlp_service_name() -> String {
    "ponyllm".to_string()
}

fn default_otlp_batch_size() -> usize {
    64
}

fn default_otlp_flush_interval_ms() -> u64 {
    2000
}

fn default_otlp_soft_watermark() -> usize {
    512
}

fn default_otlp_hard_watermark() -> usize {
    2048
}

fn default_true() -> bool {
    true
}

fn default_otlp_export_timeout_ms() -> u64 {
    5000
}

fn default_otlp_sample_rate() -> f64 {
    1.0
}

/// Configuration for `[gateway.otlp]`.
///
/// NOTE: `headers` (a TOML table) is intentionally placed last so `toml = "0.8"`
/// never raises `ValueAfterTable` when serializing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OtlpConfig {
    /// Master switch. Disabled by default (opt-in).
    #[serde(default)]
    pub enabled: bool,
    /// OTLP/HTTP traces endpoint (e.g. `http://127.0.0.1:4318/v1/traces`).
    #[serde(default = "default_otlp_endpoint")]
    pub endpoint: String,
    /// `service.name` resource attribute emitted on exported spans.
    #[serde(default = "default_otlp_service_name")]
    pub service_name: String,
    /// Maximum number of spans per exported OTLP HTTP batch.
    #[serde(default = "default_otlp_batch_size")]
    pub batch_size: usize,
    /// Periodic flush cadence in milliseconds.
    #[serde(default = "default_otlp_flush_interval_ms")]
    pub flush_interval_ms: u64,
    /// Soft watermark: reaching this queue depth triggers an immediate early
    /// flush and (when `shed_normal_above_soft = true`) sheds normal-priority
    /// spans while preserving high-priority error spans up to `hard_watermark`.
    #[serde(default = "default_otlp_soft_watermark")]
    pub soft_watermark: usize,
    /// Hard watermark: maximum in-memory queue capacity. When reached, all new
    /// spans are dropped non-blockingly so telemetry never stalls inference.
    #[serde(default = "default_otlp_hard_watermark")]
    pub hard_watermark: usize,
    /// Whether to shed normal-priority spans once `soft_watermark` is reached.
    #[serde(default = "default_true")]
    pub shed_normal_above_soft: bool,
    /// HTTP timeout for each OTLP export request in milliseconds.
    #[serde(default = "default_otlp_export_timeout_ms")]
    pub export_timeout_ms: u64,
    /// Deterministic sampling ratio in `[0.0, 1.0]` for normal spans.
    /// High-priority error/failure spans are always sampled when `sample_rate > 0.0`.
    #[serde(default = "default_otlp_sample_rate")]
    pub sample_rate: f64,
    /// Optional custom HTTP headers (e.g. `Authorization`, `x-otlp-token`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_otlp_endpoint(),
            service_name: default_otlp_service_name(),
            batch_size: default_otlp_batch_size(),
            flush_interval_ms: default_otlp_flush_interval_ms(),
            soft_watermark: default_otlp_soft_watermark(),
            hard_watermark: default_otlp_hard_watermark(),
            shed_normal_above_soft: true,
            export_timeout_ms: default_otlp_export_timeout_ms(),
            sample_rate: default_otlp_sample_rate(),
            headers: HashMap::new(),
        }
    }
}

impl OtlpConfig {
    /// Returns true if all fields match defaults (for `skip_serializing_if`).
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Normalize/clamp numerical invariants so misconfiguration cannot panic or
    /// disable backpressure bounds.
    pub fn normalized(&self) -> Self {
        let mut c = self.clone();
        c.batch_size = c.batch_size.clamp(1, 2048);
        c.flush_interval_ms = c.flush_interval_ms.clamp(50, 300_000);
        c.export_timeout_ms = c.export_timeout_ms.clamp(200, 60_000);
        c.soft_watermark = c.soft_watermark.clamp(1, 100_000);
        c.hard_watermark = c.hard_watermark.clamp(c.soft_watermark, 100_000);
        c.sample_rate = if c.sample_rate.is_nan() {
            1.0
        } else {
            c.sample_rate.clamp(0.0, 1.0)
        };
        c
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanPriority {
    Normal,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Disabled,
    SampledOut,
    Enqueued,
    EnqueuedEarlyFlush,
    ShedSoft,
    DroppedHard,
}

#[derive(Debug, Clone)]
pub struct OtlpSpanRecord {
    pub trace_id: String,
    pub span_id: String,
    pub name: String,
    pub start_time_unix_nano: u64,
    pub end_time_unix_nano: u64,
    /// OTLP StatusCode: 1 = OK, 2 = ERROR.
    pub status_code: u8,
    pub status_message: Option<String>,
    pub priority: SpanPriority,
    pub attributes: Vec<(String, OtlpAttrValue)>,
}

#[derive(Debug, Clone)]
pub enum OtlpAttrValue {
    String(String),
    Int(i64),
    Double(f64),
    Bool(bool),
}

impl OtlpAttrValue {
    fn to_otlp_json(&self) -> serde_json::Value {
        match self {
            OtlpAttrValue::String(s) => serde_json::json!({ "stringValue": s }),
            // OTLP/HTTP JSON encodes int64 values as decimal strings per spec.
            OtlpAttrValue::Int(i) => serde_json::json!({ "intValue": i.to_string() }),
            OtlpAttrValue::Double(d) => serde_json::json!({ "doubleValue": d }),
            OtlpAttrValue::Bool(b) => serde_json::json!({ "boolValue": b }),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OtlpExporterStats {
    pub enabled: bool,
    pub queue_depth: usize,
    pub enqueued_spans: u64,
    pub exported_spans: u64,
    pub exported_batches: u64,
    pub export_failures: u64,
    pub soft_watermark_hits: u64,
    pub soft_shed_spans: u64,
    pub hard_dropped_spans: u64,
}

/// Async batched OTLP/HTTP JSON trace exporter with dual-watermark backpressure.
pub struct OtlpExporter {
    config: RwLock<OtlpConfig>,
    queue: Mutex<VecDeque<OtlpSpanRecord>>,
    flush_notify: Arc<Notify>,
    http_client: reqwest::Client,
    worker_started: AtomicBool,
    enqueued_spans: AtomicU64,
    exported_spans: AtomicU64,
    exported_batches: AtomicU64,
    export_failures: AtomicU64,
    soft_watermark_hits: AtomicU64,
    soft_shed_spans: AtomicU64,
    hard_dropped_spans: AtomicU64,
}

impl std::fmt::Debug for OtlpExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtlpExporter")
            .field("stats", &self.stats())
            .finish()
    }
}

impl OtlpExporter {
    pub fn new(config: OtlpConfig) -> Arc<Self> {
        let http_client = reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            config: RwLock::new(config.normalized()),
            queue: Mutex::new(VecDeque::new()),
            flush_notify: Arc::new(Notify::new()),
            http_client,
            worker_started: AtomicBool::new(false),
            enqueued_spans: AtomicU64::new(0),
            exported_spans: AtomicU64::new(0),
            exported_batches: AtomicU64::new(0),
            export_failures: AtomicU64::new(0),
            soft_watermark_hits: AtomicU64::new(0),
            soft_shed_spans: AtomicU64::new(0),
            hard_dropped_spans: AtomicU64::new(0),
        })
    }

    /// Hot-reload configuration in place without spawning duplicate workers.
    pub fn update_config(&self, config: OtlpConfig) {
        let normalized = config.normalized();
        let mut guard = self.config.write();
        let was_enabled = guard.enabled;
        *guard = normalized.clone();
        drop(guard);
        if !normalized.enabled && was_enabled {
            self.queue.lock().clear();
        } else if normalized.enabled {
            self.flush_notify.notify_one();
        }
    }

    pub fn config(&self) -> OtlpConfig {
        self.config.read().clone()
    }

    pub fn stats(&self) -> OtlpExporterStats {
        OtlpExporterStats {
            enabled: self.config.read().enabled,
            queue_depth: self.queue.lock().len(),
            enqueued_spans: self.enqueued_spans.load(Ordering::Relaxed),
            exported_spans: self.exported_spans.load(Ordering::Relaxed),
            exported_batches: self.exported_batches.load(Ordering::Relaxed),
            export_failures: self.export_failures.load(Ordering::Relaxed),
            soft_watermark_hits: self.soft_watermark_hits.load(Ordering::Relaxed),
            soft_shed_spans: self.soft_shed_spans.load(Ordering::Relaxed),
            hard_dropped_spans: self.hard_dropped_spans.load(Ordering::Relaxed),
        }
    }

    /// Spawn the background async batch flush worker once. Safe to call even if
    /// no Tokio runtime is active yet (returns `false` in sync unit tests).
    pub fn spawn_worker(self: &Arc<Self>) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        if self
            .worker_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let exporter = Arc::clone(self);
        handle.spawn(async move {
            let mut consecutive_failures: u32 = 0;
            loop {
                let (enabled, interval_ms) = {
                    let cfg = exporter.config.read();
                    (cfg.enabled, cfg.flush_interval_ms)
                };
                if !enabled {
                    consecutive_failures = 0;
                    tokio::select! {
                        _ = exporter.flush_notify.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
                    }
                    continue;
                }
                if consecutive_failures > 0 {
                    // Exponential backoff (500ms -> 30s) when collector is unreachable
                    // so a broken endpoint never causes a hot retry spin-loop.
                    let exp = consecutive_failures.saturating_sub(1).min(6);
                    let backoff_ms = (500u64.saturating_mul(1u64 << exp)).min(30_000);
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                } else {
                    tokio::select! {
                        _ = exporter.flush_notify.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(interval_ms)) => {}
                    }
                }
                for _ in 0..8 {
                    let prev_failures = exporter.export_failures.load(Ordering::Relaxed);
                    let sent = exporter.flush_once().await;
                    if sent == 0 {
                        break;
                    }
                    let now_failures = exporter.export_failures.load(Ordering::Relaxed);
                    if now_failures > prev_failures {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        break;
                    } else {
                        consecutive_failures = 0;
                    }
                }
            }
        });
        true
    }

    /// Non-blocking enqueue governed by dual-watermark backpressure.
    pub fn enqueue(&self, span: OtlpSpanRecord) -> EnqueueOutcome {
        let cfg = self.config.read().clone();
        if !cfg.enabled {
            return EnqueueOutcome::Disabled;
        }
        if cfg.sample_rate <= 0.0 {
            return EnqueueOutcome::SampledOut;
        }
        if span.priority == SpanPriority::Normal
            && cfg.sample_rate < 1.0
            && !deterministic_sample(&span.trace_id, cfg.sample_rate)
        {
            return EnqueueOutcome::SampledOut;
        }

        let mut q = self.queue.lock();
        let len = q.len();
        if len >= cfg.hard_watermark {
            drop(q);
            self.hard_dropped_spans.fetch_add(1, Ordering::Relaxed);
            return EnqueueOutcome::DroppedHard;
        }

        if len >= cfg.soft_watermark {
            self.soft_watermark_hits.fetch_add(1, Ordering::Relaxed);
            if cfg.shed_normal_above_soft && span.priority == SpanPriority::Normal {
                drop(q);
                self.soft_shed_spans.fetch_add(1, Ordering::Relaxed);
                return EnqueueOutcome::ShedSoft;
            }
            q.push_back(span);
            let crossed = len == cfg.soft_watermark;
            drop(q);
            self.enqueued_spans.fetch_add(1, Ordering::Relaxed);
            if crossed {
                self.flush_notify.notify_one();
            }
            return EnqueueOutcome::EnqueuedEarlyFlush;
        }

        q.push_back(span);
        let new_len = q.len();
        drop(q);
        self.enqueued_spans.fetch_add(1, Ordering::Relaxed);
        if new_len >= cfg.batch_size || new_len >= cfg.soft_watermark {
            self.flush_notify.notify_one();
        }
        EnqueueOutcome::Enqueued
    }

    /// Pop up to `batch_size` spans and export one OTLP/HTTP JSON batch.
    /// Returns the number of spans drained (even if the HTTP export failed).
    pub async fn flush_once(&self) -> usize {
        let cfg = self.config.read().clone();
        if !cfg.enabled {
            return 0;
        }

        let batch: Vec<OtlpSpanRecord> = {
            let mut q = self.queue.lock();
            let count = q.len().min(cfg.batch_size);
            if count == 0 {
                return 0;
            }
            let mut out = Vec::with_capacity(count);
            for _ in 0..count {
                if let Some(item) = q.pop_front() {
                    out.push(item);
                }
            }
            out
        };

        let batch_len = batch.len();
        let safe_ep = sanitize_endpoint_for_log(&cfg.endpoint);
        if !is_valid_otlp_endpoint(&cfg.endpoint) {
            self.export_failures.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                endpoint = %safe_ep,
                "OTLP export skipped: endpoint must use http:// or https://"
            );
            return batch_len;
        }

        let payload = build_otlp_export_payload(&cfg.service_name, &batch);
        let mut req = self
            .http_client
            .post(&cfg.endpoint)
            .timeout(Duration::from_millis(cfg.export_timeout_ms))
            .header("content-type", "application/json")
            .json(&payload);

        for (k, v) in &cfg.headers {
            if let Some((hn, hv)) = validated_header_pair(k, v) {
                req = req.header(hn, hv);
            }
        }

        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                self.exported_spans
                    .fetch_add(batch_len as u64, Ordering::Relaxed);
                self.exported_batches.fetch_add(1, Ordering::Relaxed);
            }
            Ok(resp) => {
                self.export_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    status = resp.status().as_u16(),
                    endpoint = %safe_ep,
                    spans = batch_len,
                    "OTLP batch export returned non-2xx status"
                );
            }
            Err(err) => {
                self.export_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    error = %err,
                    endpoint = %safe_ep,
                    spans = batch_len,
                    "OTLP batch export request failed"
                );
            }
        }
        batch_len
    }
}

impl Projection for OtlpExporter {
    fn apply(&self, env: &EventEnvelope) {
        if !self.config.read().enabled {
            return;
        }
        if let Some(span) = span_from_event_envelope(env) {
            let _ = self.enqueue(span);
        }
    }
}

/// Validate endpoint scheme so misconfigured non-HTTP URLs are rejected cleanly.
pub fn is_valid_otlp_endpoint(endpoint: &str) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
}

fn validated_header_pair(
    k: &str,
    v: &str,
) -> Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> {
    let lower = k.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "" | "host" | "content-length" | "transfer-encoding" | "content-type"
    ) {
        return None;
    }
    let hn = reqwest::header::HeaderName::from_bytes(k.trim().as_bytes()).ok()?;
    let hv = reqwest::header::HeaderValue::from_str(v).ok()?;
    Some((hn, hv))
}

fn sanitize_endpoint_for_log(endpoint: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(endpoint.trim()) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        parsed.to_string()
    } else {
        "<invalid-endpoint>".to_string()
    }
}

fn deterministic_sample(trace_id: &str, sample_rate: f64) -> bool {
    let hash = Sha256::digest(trace_id.as_bytes());
    let num = u64::from_be_bytes([
        hash[0], hash[1], hash[2], hash[3], hash[4], hash[5], hash[6], hash[7],
    ]);
    let ratio = (num as f64) / (u64::MAX as f64);
    ratio < sample_rate
}

fn derive_ids(request_id: &str, seq: u64) -> (String, String) {
    let mut h = Sha256::new();
    h.update(request_id.as_bytes());
    h.update(b"::");
    h.update(seq.to_le_bytes());
    let digest = h.finalize();
    // 16 bytes -> 32 hex chars for traceId; next 8 bytes -> 16 hex chars for spanId.
    // W3C Trace Context forbids all-zero traceId or spanId.
    let mut trace_bytes = [0u8; 16];
    trace_bytes.copy_from_slice(&digest[0..16]);
    if trace_bytes.iter().all(|&b| b == 0) {
        trace_bytes[15] = 1;
    }
    let mut span_bytes = [0u8; 8];
    span_bytes.copy_from_slice(&digest[16..24]);
    if span_bytes.iter().all(|&b| b == 0) {
        span_bytes[7] = 1;
    }
    let mut trace_id = String::with_capacity(32);
    for b in &trace_bytes {
        trace_id.push_str(&format!("{:02x}", b));
    }
    let mut span_id = String::with_capacity(16);
    for b in &span_bytes {
        span_id.push_str(&format!("{:02x}", b));
    }
    (trace_id, span_id)
}

/// Convert terminal [`EventEnvelope`] variants into OTLP spans with `gen_ai.*`
/// semantic convention attributes. Non-terminal lifecycle events return `None`.
pub fn span_from_event_envelope(env: &EventEnvelope) -> Option<OtlpSpanRecord> {
    let end_ns = env.wall_ms.saturating_mul(1_000_000);
    let mut attrs: Vec<(String, OtlpAttrValue)> = Vec::with_capacity(12);
    if !env.request_id.is_empty() {
        attrs.push((
            "ponyllm.request_id".to_string(),
            OtlpAttrValue::String(env.request_id.clone()),
        ));
    }
    if let Some(ref p) = env.provider {
        attrs.push(("gen_ai.system".to_string(), OtlpAttrValue::String(p.clone())));
    }
    if let Some(ref m) = env.model {
        attrs.push((
            "gen_ai.request.model".to_string(),
            OtlpAttrValue::String(m.clone()),
        ));
    }
    if !env.endpoint.is_empty() {
        attrs.push((
            "ponyllm.endpoint".to_string(),
            OtlpAttrValue::String(env.endpoint.clone()),
        ));
    }

    let (duration_ms, status_code, status_message, priority, streaming) = match &env.event {
        GatewayEvent::RequestCompleted {
            key_id,
            status_code,
            latency_ms,
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            tps,
            ..
        } => {
            if let Some(k) = key_id {
                attrs.push(("ponyllm.key_id".to_string(), OtlpAttrValue::String(k.clone())));
            }
            attrs.push((
                "http.response.status_code".to_string(),
                OtlpAttrValue::Int(*status_code as i64),
            ));
            attrs.push((
                "gen_ai.usage.input_tokens".to_string(),
                OtlpAttrValue::Int(*prompt_tokens as i64),
            ));
            attrs.push((
                "gen_ai.usage.output_tokens".to_string(),
                OtlpAttrValue::Int(*completion_tokens as i64),
            ));
            if *cached_tokens > 0 {
                attrs.push((
                    "gen_ai.usage.cached_tokens".to_string(),
                    OtlpAttrValue::Int(*cached_tokens as i64),
                ));
            }
            if let Some(t) = tps {
                attrs.push(("ponyllm.tps".to_string(), OtlpAttrValue::Double(*t)));
            }
            let is_err = *status_code >= 400;
            (
                *latency_ms,
                if is_err { 2 } else { 1 },
                None,
                if is_err {
                    SpanPriority::High
                } else {
                    SpanPriority::Normal
                },
                false,
            )
        }
        GatewayEvent::RequestFailed {
            status_code,
            latency_ms,
            error,
            ..
        } => {
            attrs.push((
                "http.response.status_code".to_string(),
                OtlpAttrValue::Int(*status_code as i64),
            ));
            (
                *latency_ms,
                2,
                Some(error.chars().take(256).collect()),
                SpanPriority::High,
                false,
            )
        }
        GatewayEvent::StreamCompleted {
            key_id,
            flow,
            stages,
            ..
        } => {
            if let Some(k) = key_id {
                attrs.push(("ponyllm.key_id".to_string(), OtlpAttrValue::String(k.clone())));
            }
            attrs.push((
                "http.response.status_code".to_string(),
                OtlpAttrValue::Int(200),
            ));
            attrs.push((
                "gen_ai.usage.input_tokens".to_string(),
                OtlpAttrValue::Int(flow.prompt_tokens as i64),
            ));
            attrs.push((
                "gen_ai.usage.output_tokens".to_string(),
                OtlpAttrValue::Int(flow.completion_tokens as i64),
            ));
            if flow.cached_tokens > 0 {
                attrs.push((
                    "gen_ai.usage.cached_tokens".to_string(),
                    OtlpAttrValue::Int(flow.cached_tokens as i64),
                ));
            }
            if let Some(ttft) = stages.downstream_ttft_ms.or(stages.upstream_ttft_ms) {
                attrs.push(("ponyllm.ttft_ms".to_string(), OtlpAttrValue::Double(ttft)));
            }
            attrs.push((
                "ponyllm.stream.chunks".to_string(),
                OtlpAttrValue::Int(flow.chunks as i64),
            ));
            (flow.ttlb_ms, 1, None, SpanPriority::Normal, true)
        }
        GatewayEvent::StreamFailed {
            key_id,
            error,
            flow,
            ..
        } => {
            if let Some(k) = key_id {
                attrs.push(("ponyllm.key_id".to_string(), OtlpAttrValue::String(k.clone())));
            }
            let dur = flow.as_ref().map(|f| f.ttlb_ms).unwrap_or(env.elapsed_ms);
            (
                dur,
                2,
                Some(error.chars().take(256).collect()),
                SpanPriority::High,
                true,
            )
        }
        GatewayEvent::StreamCancelled {
            key_id,
            chunks,
            ttlb_ms,
            ..
        } => {
            if let Some(k) = key_id {
                attrs.push(("ponyllm.key_id".to_string(), OtlpAttrValue::String(k.clone())));
            }
            attrs.push((
                "ponyllm.stream.chunks".to_string(),
                OtlpAttrValue::Int(*chunks as i64),
            ));
            (
                *ttlb_ms,
                2,
                Some("client_cancelled".to_string()),
                SpanPriority::High,
                true,
            )
        }
        _ => return None,
    };

    attrs.push((
        "ponyllm.streaming".to_string(),
        OtlpAttrValue::Bool(streaming),
    ));

    let dur_ns = if duration_ms.is_finite() && duration_ms > 0.0 {
        (duration_ms * 1_000_000.0) as u64
    } else {
        0
    };
    let start_ns = end_ns.saturating_sub(dur_ns);
    let (trace_id, span_id) = derive_ids(&env.request_id, env.seq);
    let name = match env.endpoint.as_str() {
        "/v1/chat/completions" => "gen_ai.chat".to_string(),
        "/v1/messages" => "gen_ai.messages".to_string(),
        "/v1/responses" => "gen_ai.responses".to_string(),
        other if !other.is_empty() => format!("gen_ai.{}", other.trim_start_matches('/')),
        _ => "gen_ai.request".to_string(),
    };

    Some(OtlpSpanRecord {
        trace_id,
        span_id,
        name,
        start_time_unix_nano: start_ns,
        end_time_unix_nano: end_ns,
        status_code,
        status_message,
        priority,
        attributes: attrs,
    })
}

/// Encode a batch of spans into a standard OTLP/HTTP JSON
/// `ExportTraceServiceRequest`.
pub fn build_otlp_export_payload(
    service_name: &str,
    spans: &[OtlpSpanRecord],
) -> serde_json::Value {
    let encoded_spans: Vec<serde_json::Value> = spans
        .iter()
        .map(|s| {
            let attributes: Vec<serde_json::Value> = s
                .attributes
                .iter()
                .map(|(k, v)| {
                    serde_json::json!({
                        "key": k,
                        "value": v.to_otlp_json()
                    })
                })
                .collect();
            let mut status = serde_json::json!({ "code": s.status_code });
            if let Some(ref msg) = s.status_message {
                status["message"] = serde_json::Value::String(msg.clone());
            }
            serde_json::json!({
                "traceId": s.trace_id,
                "spanId": s.span_id,
                "name": s.name,
                "kind": 2,
                "startTimeUnixNano": s.start_time_unix_nano.to_string(),
                "endTimeUnixNano": s.end_time_unix_nano.to_string(),
                "attributes": attributes,
                "status": status
            })
        })
        .collect();

    serde_json::json!({
        "resourceSpans": [
            {
                "resource": {
                    "attributes": [
                        {
                            "key": "service.name",
                            "value": { "stringValue": service_name }
                        }
                    ]
                },
                "scopeSpans": [
                    {
                        "scope": {
                            "name": "ponyllm.gateway",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "spans": encoded_spans
                    }
                ]
            }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_span(id: &str, priority: SpanPriority) -> OtlpSpanRecord {
        let (trace_id, span_id) = derive_ids(id, 1);
        OtlpSpanRecord {
            trace_id,
            span_id,
            name: "gen_ai.chat".to_string(),
            start_time_unix_nano: 1_700_000_000_000_000_000,
            end_time_unix_nano: 1_700_000_000_050_000_000,
            status_code: if priority == SpanPriority::High { 2 } else { 1 },
            status_message: None,
            priority,
            attributes: vec![
                ("gen_ai.system".into(), OtlpAttrValue::String("openai".into())),
                ("gen_ai.request.model".into(), OtlpAttrValue::String("gpt-5".into())),
                ("gen_ai.usage.input_tokens".into(), OtlpAttrValue::Int(10)),
                ("gen_ai.usage.output_tokens".into(), OtlpAttrValue::Int(5)),
            ],
        }
    }

    #[test]
    fn dual_watermark_backpressure_sheds_normal_and_hard_drops() {
        let exporter = OtlpExporter::new(OtlpConfig {
            enabled: true,
            soft_watermark: 2,
            hard_watermark: 4,
            shed_normal_above_soft: true,
            ..Default::default()
        });

        // Below soft watermark: Normal spans enqueue normally.
        assert_eq!(
            exporter.enqueue(sample_span("r1", SpanPriority::Normal)),
            EnqueueOutcome::Enqueued
        );
        assert_eq!(
            exporter.enqueue(sample_span("r2", SpanPriority::Normal)),
            EnqueueOutcome::Enqueued
        );
        // At soft watermark (len == 2): Normal is shed, High is still accepted!
        assert_eq!(
            exporter.enqueue(sample_span("r3", SpanPriority::Normal)),
            EnqueueOutcome::ShedSoft
        );
        assert_eq!(
            exporter.enqueue(sample_span("r4", SpanPriority::High)),
            EnqueueOutcome::EnqueuedEarlyFlush
        );
        assert_eq!(
            exporter.enqueue(sample_span("r5", SpanPriority::High)),
            EnqueueOutcome::EnqueuedEarlyFlush
        );
        // At hard watermark (len == 4): even High is dropped non-blockingly!
        assert_eq!(
            exporter.enqueue(sample_span("r6", SpanPriority::High)),
            EnqueueOutcome::DroppedHard
        );

        let st = exporter.stats();
        assert_eq!(st.queue_depth, 4);
        assert_eq!(st.enqueued_spans, 4);
        assert_eq!(st.soft_shed_spans, 1);
        assert_eq!(st.hard_dropped_spans, 1);
        assert!(st.soft_watermark_hits >= 3);
    }

    #[test]
    fn otlp_payload_matches_standard_json_schema() {
        let span = sample_span("req_schema_1", SpanPriority::Normal);
        let json = build_otlp_export_payload("ponyllm-test", &[span]);
        assert_eq!(
            json["resourceSpans"][0]["resource"]["attributes"][0]["key"],
            "service.name"
        );
        assert_eq!(
            json["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
            "ponyllm-test"
        );
        let spans = json["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0]["name"], "gen_ai.chat");
        assert_eq!(spans[0]["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(spans[0]["spanId"].as_str().unwrap().len(), 16);
    }

    #[test]
    fn projection_maps_terminal_gateway_events() {
        let env = EventEnvelope {
            seq: 7,
            request_id: "req_otlp_7".to_string(),
            session_id: None,
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4".to_string()),
            endpoint: "/v1/messages".to_string(),
            wall_ms: 1_700_000_000_500,
            elapsed_ms: 120.0,
            event: GatewayEvent::RequestCompleted {
                key_id: Some("k1".to_string()),
                status_code: 200,
                latency_ms: 120.0,
                prompt_tokens: 42,
                completion_tokens: 18,
                cached_tokens: 4,
                tps: Some(30.0),
                request_snippet: None,
                response_snippet: None,
            },
        };
        let span = span_from_event_envelope(&env).expect("expected span");
        assert_eq!(span.name, "gen_ai.messages");
        assert_eq!(span.status_code, 1);
        assert_eq!(span.priority, SpanPriority::Normal);
        assert_eq!(
            span.end_time_unix_nano - span.start_time_unix_nano,
            120_000_000
        );
    }
}
