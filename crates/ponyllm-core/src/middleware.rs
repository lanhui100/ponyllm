//! Data-plane lightweight middleware pipeline (Item 3 / P1).
//!
//! Provides a 5-stage composable hook lifecycle inspired by Magpie:
//! 1. `on_request`   — inbound request inspection/mutation/rejection before routing
//! 2. `on_account`   — authenticated key/user context annotation or policy enforcement
//! 3. `on_provider`  — pre-dispatch upstream payload/header customization per target
//! 4. `on_sse_event` — per-chunk SSE `data:` transformation on streaming responses
//! 5. `on_response`  — non-streaming JSON response transformation & response headers
//!
//! Every stage enforces a per-middleware wall-clock timeout with **Fail-Open**
//! semantics: if a middleware times out or returns an internal error, the pipeline
//! logs a warning, increments `fail_open_count`, and continues with the previous
//! state. Explicit `MiddlewareAction::Reject` verdicts are honored immediately.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Default timeout for request/account/provider/response hooks (50ms).
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_millis(50);
/// Default tight timeout for per-chunk SSE event hooks (10ms).
pub const DEFAULT_SSE_HOOK_TIMEOUT: Duration = Duration::from_millis(10);
/// Hard upper bound on a single middleware's configured timeout (5s).
const MAX_HOOK_TIMEOUT_MS: u64 = 5_000;

/// Headers that middlewares are never allowed to overwrite on outbound upstream requests.
pub const FORBIDDEN_UPSTREAM_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "proxy-authorization",
    "proxy-authenticate",
    "cookie",
    "host",
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "via",
    "x-pony-hops",
];

/// Security/framing headers that middlewares are never allowed to overwrite on downstream responses.
pub const FORBIDDEN_RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
    "set-cookie",
    "location",
    "access-control-allow-origin",
    "access-control-allow-credentials",
    "strict-transport-security",
    "content-security-policy",
    "www-authenticate",
];

/// Boxed future returned by middleware hooks.
pub type HookFuture<'a> = Pin<Box<dyn Future<Output = Result<MiddlewareAction, String>> + Send + 'a>>;

/// Decision returned by a middleware hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiddlewareAction {
    /// Proceed to the next middleware / stage.
    Continue,
    /// Short-circuit the request and return an HTTP error to the client.
    Reject {
        status: u16,
        code: String,
        message: String,
    },
}

/// Mutable per-request context shared across all 5 middleware stages.
#[derive(Debug, Clone, Default)]
pub struct MiddlewareContext {
    pub request_id: String,
    pub endpoint: String,
    pub model: String,
    pub stream: bool,
    pub gateway_key_id: Option<String>,
    pub user_id: Option<String>,
    pub provider_name: Option<String>,
    pub physical_model: Option<String>,
    pub target_url: Option<String>,
    /// Safe extra headers to attach to outbound upstream requests.
    pub upstream_headers: Vec<(String, String)>,
    /// Extra headers to attach to the downstream HTTP response.
    pub response_headers: Vec<(String, String)>,
    /// Cross-stage key/value metadata bag for middlewares.
    pub metadata: HashMap<String, String>,
}

impl MiddlewareContext {
    pub fn new(
        request_id: impl Into<String>,
        endpoint: impl Into<String>,
        model: impl Into<String>,
        stream: bool,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            endpoint: endpoint.into(),
            model: model.into(),
            stream,
            ..Default::default()
        }
    }

    /// Add a safe upstream header (ignores credential/hop-by-hop/loop-guard headers and CR/LF).
    pub fn add_upstream_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let n = name.into();
        let v = value.into();
        let lower = n.trim().to_ascii_lowercase();
        if lower.is_empty()
            || FORBIDDEN_UPSTREAM_HEADERS.contains(&lower.as_str())
            || n.contains('\r')
            || n.contains('\n')
            || v.contains('\r')
            || v.contains('\n')
        {
            return;
        }
        self.upstream_headers.push((lower, v));
    }

    /// Add a safe downstream response header (ignores framing/security headers and CR/LF).
    pub fn add_response_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let n = name.into();
        let v = value.into();
        let lower = n.trim().to_ascii_lowercase();
        if lower.is_empty()
            || FORBIDDEN_RESPONSE_HEADERS.contains(&lower.as_str())
            || n.contains('\r')
            || n.contains('\n')
            || v.contains('\r')
            || v.contains('\n')
        {
            return;
        }
        self.response_headers.push((lower, v));
    }
}

/// Trait implemented by built-in and custom data-plane middlewares.
pub trait DataPlaneMiddleware: Send + Sync + std::fmt::Debug {
    /// Human-readable middleware name for logs and metrics.
    fn name(&self) -> &str;

    /// Optional per-middleware timeout override.
    fn timeout(&self) -> Option<Duration> {
        None
    }

    fn on_request<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        _body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async { Ok(MiddlewareAction::Continue) })
    }

    fn on_account<'a>(&'a self, _ctx: &'a mut MiddlewareContext) -> HookFuture<'a> {
        Box::pin(async { Ok(MiddlewareAction::Continue) })
    }

    fn on_provider<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        _upstream_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async { Ok(MiddlewareAction::Continue) })
    }

    fn on_sse_event<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        _event_data: &'a mut String,
    ) -> HookFuture<'a> {
        Box::pin(async { Ok(MiddlewareAction::Continue) })
    }

    fn on_response<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        _response_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async { Ok(MiddlewareAction::Continue) })
    }
}

fn default_true() -> bool {
    true
}

/// Declarative TOML/JSON configuration entry for a built-in middleware (`[[gateway.middlewares]]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MiddlewareEntryConfig {
    /// Built-in middleware kind:
    /// `system_prompt_inject` | `max_tokens_clamp` | `header_inject` | `content_filter` | `request_audit_tag`
    pub kind: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// Ordered data-plane middleware pipeline with per-hook timeout Fail-Open protection.
#[derive(Debug)]
pub struct MiddlewarePipeline {
    middlewares: Vec<Arc<dyn DataPlaneMiddleware>>,
    default_timeout: Duration,
    sse_timeout: Duration,
    fail_open_count: AtomicU64,
}

impl Default for MiddlewarePipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl MiddlewarePipeline {
    pub fn new() -> Self {
        Self {
            middlewares: Vec::new(),
            default_timeout: DEFAULT_HOOK_TIMEOUT,
            sse_timeout: DEFAULT_SSE_HOOK_TIMEOUT,
            fail_open_count: AtomicU64::new(0),
        }
    }

    pub fn with_timeouts(mut self, default_timeout: Duration, sse_timeout: Duration) -> Self {
        self.default_timeout = default_timeout;
        self.sse_timeout = sse_timeout;
        self
    }

    pub fn push(&mut self, mw: Arc<dyn DataPlaneMiddleware>) {
        self.middlewares.push(mw);
    }

    pub fn is_empty(&self) -> bool {
        self.middlewares.is_empty()
    }

    pub fn len(&self) -> usize {
        self.middlewares.len()
    }

    /// Number of middleware hook invocations that timed out or errored and failed open.
    pub fn fail_open_count(&self) -> u64 {
        self.fail_open_count.load(Ordering::Relaxed)
    }

    /// Construct a pipeline from declarative `[[gateway.middlewares]]` config entries.
    pub fn from_configs(entries: &[MiddlewareEntryConfig]) -> Self {
        let mut pipeline = Self::new();
        for entry in entries {
            if !entry.enabled {
                continue;
            }
            let timeout = entry
                .timeout_ms
                .map(|ms| Duration::from_millis(ms.clamp(1, MAX_HOOK_TIMEOUT_MS)));
            match build_builtin_middleware(&entry.kind, timeout, &entry.params) {
                Some(mw) => pipeline.push(mw),
                None => {
                    tracing::warn!(
                        kind = %entry.kind,
                        "Unknown or invalid built-in middleware kind; skipping"
                    );
                }
            }
        }
        pipeline
    }

    pub async fn run_on_request(
        &self,
        ctx: &mut MiddlewareContext,
        body: &mut Value,
    ) -> MiddlewareAction {
        if self.middlewares.is_empty() {
            return MiddlewareAction::Continue;
        }
        for mw in &self.middlewares {
            let timeout = mw.timeout().unwrap_or(self.default_timeout);
            match tokio::time::timeout(timeout, mw.on_request(ctx, body)).await {
                Ok(Ok(MiddlewareAction::Continue)) => {}
                Ok(Ok(reject @ MiddlewareAction::Reject { .. })) => return reject,
                Ok(Err(err)) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_request", error = %err, "Middleware error; failing open");
                }
                Err(_) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_request", timeout_ms = timeout.as_millis() as u64, "Middleware timed out; failing open");
                }
            }
        }
        MiddlewareAction::Continue
    }

    pub async fn run_on_account(&self, ctx: &mut MiddlewareContext) -> MiddlewareAction {
        if self.middlewares.is_empty() {
            return MiddlewareAction::Continue;
        }
        for mw in &self.middlewares {
            let timeout = mw.timeout().unwrap_or(self.default_timeout);
            match tokio::time::timeout(timeout, mw.on_account(ctx)).await {
                Ok(Ok(MiddlewareAction::Continue)) => {}
                Ok(Ok(reject @ MiddlewareAction::Reject { .. })) => return reject,
                Ok(Err(err)) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_account", error = %err, "Middleware error; failing open");
                }
                Err(_) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_account", timeout_ms = timeout.as_millis() as u64, "Middleware timed out; failing open");
                }
            }
        }
        MiddlewareAction::Continue
    }

    pub async fn run_on_provider(
        &self,
        ctx: &mut MiddlewareContext,
        upstream_body: &mut Value,
    ) -> MiddlewareAction {
        if self.middlewares.is_empty() {
            return MiddlewareAction::Continue;
        }
        for mw in &self.middlewares {
            let timeout = mw.timeout().unwrap_or(self.default_timeout);
            match tokio::time::timeout(timeout, mw.on_provider(ctx, upstream_body)).await {
                Ok(Ok(MiddlewareAction::Continue)) => {}
                Ok(Ok(reject @ MiddlewareAction::Reject { .. })) => return reject,
                Ok(Err(err)) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_provider", error = %err, "Middleware error; failing open");
                }
                Err(_) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_provider", timeout_ms = timeout.as_millis() as u64, "Middleware timed out; failing open");
                }
            }
        }
        MiddlewareAction::Continue
    }

    pub async fn run_on_sse_event(
        &self,
        ctx: &mut MiddlewareContext,
        event_data: &mut String,
    ) -> MiddlewareAction {
        if self.middlewares.is_empty() {
            return MiddlewareAction::Continue;
        }
        for mw in &self.middlewares {
            let timeout = mw.timeout().unwrap_or(self.sse_timeout).min(self.sse_timeout.max(Duration::from_millis(50)));
            match tokio::time::timeout(timeout, mw.on_sse_event(ctx, event_data)).await {
                Ok(Ok(MiddlewareAction::Continue)) => {}
                Ok(Ok(reject @ MiddlewareAction::Reject { .. })) => return reject,
                Ok(Err(err)) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_sse_event", error = %err, "Middleware error; failing open");
                }
                Err(_) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_sse_event", timeout_ms = timeout.as_millis() as u64, "Middleware timed out; failing open");
                }
            }
        }
        MiddlewareAction::Continue
    }

    pub async fn run_on_response(
        &self,
        ctx: &mut MiddlewareContext,
        response_body: &mut Value,
    ) -> MiddlewareAction {
        if self.middlewares.is_empty() {
            return MiddlewareAction::Continue;
        }
        for mw in &self.middlewares {
            let timeout = mw.timeout().unwrap_or(self.default_timeout);
            match tokio::time::timeout(timeout, mw.on_response(ctx, response_body)).await {
                Ok(Ok(MiddlewareAction::Continue)) => {}
                Ok(Ok(reject @ MiddlewareAction::Reject { .. })) => return reject,
                Ok(Err(err)) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_response", error = %err, "Middleware error; failing open");
                }
                Err(_) => {
                    self.fail_open_count.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(middleware = mw.name(), stage = "on_response", timeout_ms = timeout.as_millis() as u64, "Middleware timed out; failing open");
                }
            }
        }
        MiddlewareAction::Continue
    }
}

// ============================================================================
// Built-in Data-Plane Middlewares
// ============================================================================

/// 1. `system_prompt_inject`: injects a system instruction into OpenAI `messages`,
///    Anthropic `system`, or Responses `instructions`.
#[derive(Debug)]
pub struct SystemPromptInjectMiddleware {
    prompt: String,
    timeout: Option<Duration>,
}

impl SystemPromptInjectMiddleware {
    pub fn new(prompt: impl Into<String>, timeout: Option<Duration>) -> Self {
        Self {
            prompt: prompt.into(),
            timeout,
        }
    }
}

impl DataPlaneMiddleware for SystemPromptInjectMiddleware {
    fn name(&self) -> &str {
        "system_prompt_inject"
    }
    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
    fn on_request<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if self.prompt.is_empty() {
                return Ok(MiddlewareAction::Continue);
            }
            if ctx.endpoint.starts_with("/v1/messages") {
                if let Some(obj) = body.as_object_mut() {
                    match obj.get_mut("system") {
                        Some(Value::String(existing)) => {
                            *existing = format!("{}\n{}", self.prompt, existing);
                        }
                        Some(Value::Array(blocks)) => {
                            blocks.insert(0, json!({ "type": "text", "text": self.prompt }));
                        }
                        _ => {
                            obj.insert("system".to_string(), Value::String(self.prompt.clone()));
                        }
                    }
                }
            } else if ctx.endpoint.starts_with("/v1/responses") {
                if let Some(obj) = body.as_object_mut() {
                    match obj.get_mut("instructions") {
                        Some(Value::String(existing)) => {
                            *existing = format!("{}\n{}", self.prompt, existing);
                        }
                        _ => {
                            obj.insert(
                                "instructions".to_string(),
                                Value::String(self.prompt.clone()),
                            );
                        }
                    }
                }
            } else if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
                msgs.insert(
                    0,
                    json!({ "role": "system", "content": self.prompt }),
                );
            }
            Ok(MiddlewareAction::Continue)
        })
    }
}

/// 2. `max_tokens_clamp`: clamps `max_tokens`, `max_completion_tokens`, and
///    `max_output_tokens` to a configured upper bound.
#[derive(Debug)]
pub struct MaxTokensClampMiddleware {
    max_tokens: u64,
    timeout: Option<Duration>,
}

impl MaxTokensClampMiddleware {
    pub fn new(max_tokens: u64, timeout: Option<Duration>) -> Self {
        Self {
            max_tokens: max_tokens.max(1),
            timeout,
        }
    }
}

impl MaxTokensClampMiddleware {
    fn clamp_body(&self, body: &mut Value) {
        if let Some(obj) = body.as_object_mut() {
            for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
                if let Some(v) = obj.get(field).and_then(Value::as_u64) {
                    if v > self.max_tokens {
                        obj.insert(field.to_string(), json!(self.max_tokens));
                    }
                }
            }
        }
    }
}

impl DataPlaneMiddleware for MaxTokensClampMiddleware {
    fn name(&self) -> &str {
        "max_tokens_clamp"
    }
    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
    fn on_request<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            self.clamp_body(body);
            Ok(MiddlewareAction::Continue)
        })
    }
    fn on_provider<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        upstream_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            self.clamp_body(upstream_body);
            Ok(MiddlewareAction::Continue)
        })
    }
}

/// 3. `header_inject`: injects configured response headers (`on_response`) and/or
///    safe upstream headers (`on_provider`).
#[derive(Debug)]
pub struct HeaderInjectMiddleware {
    upstream_headers: Vec<(String, String)>,
    response_headers: Vec<(String, String)>,
    timeout: Option<Duration>,
}

impl HeaderInjectMiddleware {
    pub fn new(
        upstream_headers: Vec<(String, String)>,
        response_headers: Vec<(String, String)>,
        timeout: Option<Duration>,
    ) -> Self {
        Self {
            upstream_headers,
            response_headers,
            timeout,
        }
    }
}

impl DataPlaneMiddleware for HeaderInjectMiddleware {
    fn name(&self) -> &str {
        "header_inject"
    }
    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
    fn on_provider<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        _upstream_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            for (k, v) in &self.upstream_headers {
                ctx.add_upstream_header(k.clone(), v.clone());
            }
            Ok(MiddlewareAction::Continue)
        })
    }
    fn on_response<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        _response_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            for (k, v) in &self.response_headers {
                ctx.add_response_header(k.clone(), v.clone());
            }
            Ok(MiddlewareAction::Continue)
        })
    }
}

/// 4. `content_filter`: rejects requests containing blocked substrings on `on_request`,
///    and optionally redacts configured substrings on `on_response` and `on_sse_event`.
#[derive(Debug)]
pub struct ContentFilterMiddleware {
    block_keywords: Vec<String>,
    redact_keywords: Vec<String>,
    replacement: String,
    timeout: Option<Duration>,
}

impl ContentFilterMiddleware {
    pub fn new(
        block_keywords: Vec<String>,
        redact_keywords: Vec<String>,
        replacement: impl Into<String>,
        timeout: Option<Duration>,
    ) -> Self {
        Self {
            block_keywords: block_keywords
                .into_iter()
                .map(|s| s.to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            redact_keywords: redact_keywords
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
            replacement: replacement.into(),
            timeout,
        }
    }

    fn contains_blocked_keyword(&self, val: &Value) -> bool {
        match val {
            Value::String(s) => {
                // Skip large base64/data-URL payloads to avoid CPU/memory DoS
                if s.len() > 65_536 && (s.starts_with("data:") || !s.contains(' ')) {
                    return false;
                }
                let lower = s.to_ascii_lowercase();
                self.block_keywords.iter().any(|kw| lower.contains(kw.as_str()))
            }
            Value::Array(arr) => arr.iter().any(|item| self.contains_blocked_keyword(item)),
            Value::Object(map) => map.values().any(|v| self.contains_blocked_keyword(v)),
            _ => false,
        }
    }

    fn redact_value(&self, val: &mut Value) {
        match val {
            Value::String(s) => {
                for kw in &self.redact_keywords {
                    if s.contains(kw.as_str()) {
                        *s = s.replace(kw.as_str(), &self.replacement);
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    self.redact_value(item);
                }
            }
            Value::Object(map) => {
                for (_, v) in map.iter_mut() {
                    self.redact_value(v);
                }
            }
            _ => {}
        }
    }
}

impl DataPlaneMiddleware for ContentFilterMiddleware {
    fn name(&self) -> &str {
        "content_filter"
    }
    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
    fn on_request<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if !self.block_keywords.is_empty() && self.contains_blocked_keyword(body) {
                return Ok(MiddlewareAction::Reject {
                    status: 400,
                    code: "content_policy_violation".to_string(),
                    message: "Request blocked by gateway content filter".to_string(),
                });
            }
            Ok(MiddlewareAction::Continue)
        })
    }
    fn on_sse_event<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        event_data: &'a mut String,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if self.redact_keywords.is_empty() {
                return Ok(MiddlewareAction::Continue);
            }
            // Parse JSON payload so replacements containing `"` or `\` stay valid JSON.
            if let Ok(mut parsed) = serde_json::from_str::<Value>(event_data) {
                self.redact_value(&mut parsed);
                if let Ok(serialized) = serde_json::to_string(&parsed) {
                    *event_data = serialized;
                }
            } else {
                for kw in &self.redact_keywords {
                    if event_data.contains(kw.as_str()) {
                        *event_data = event_data.replace(kw.as_str(), &self.replacement);
                    }
                }
            }
            Ok(MiddlewareAction::Continue)
        })
    }
    fn on_response<'a>(
        &'a self,
        _ctx: &'a mut MiddlewareContext,
        response_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if !self.redact_keywords.is_empty() {
                self.redact_value(response_body);
            }
            Ok(MiddlewareAction::Continue)
        })
    }
}

/// 5. `request_audit_tag`: stamps lightweight stage-traversal headers on responses.
#[derive(Debug)]
pub struct RequestAuditTagMiddleware {
    header_name: String,
    timeout: Option<Duration>,
}

impl RequestAuditTagMiddleware {
    pub fn new(header_name: Option<String>, timeout: Option<Duration>) -> Self {
        Self {
            header_name: header_name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "x-pony-mw-pipeline".to_string()),
            timeout,
        }
    }
}

impl DataPlaneMiddleware for RequestAuditTagMiddleware {
    fn name(&self) -> &str {
        "request_audit_tag"
    }
    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
    fn on_account<'a>(&'a self, ctx: &'a mut MiddlewareContext) -> HookFuture<'a> {
        Box::pin(async move {
            ctx.metadata.insert("mw_account_seen".to_string(), "1".to_string());
            Ok(MiddlewareAction::Continue)
        })
    }
    fn on_provider<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        _upstream_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if let Some(ref p) = ctx.provider_name {
                ctx.metadata.insert("mw_provider".to_string(), p.clone());
            }
            Ok(MiddlewareAction::Continue)
        })
    }
    fn on_response<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        _response_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let tag = ctx
                .metadata
                .get("mw_provider")
                .map(|p| format!("active;provider={p}"))
                .unwrap_or_else(|| "active".to_string());
            ctx.add_response_header(self.header_name.clone(), tag);
            Ok(MiddlewareAction::Continue)
        })
    }
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_header_map(val: Option<&Value>) -> Vec<(String, String)> {
    val.and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn build_builtin_middleware(
    kind: &str,
    timeout: Option<Duration>,
    params: &Value,
) -> Option<Arc<dyn DataPlaneMiddleware>> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "system_prompt_inject" => {
            let prompt = params.get("prompt").and_then(Value::as_str).unwrap_or("");
            Some(Arc::new(SystemPromptInjectMiddleware::new(prompt, timeout)))
        }
        "max_tokens_clamp" => {
            let max_tokens = params
                .get("max_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(4096);
            Some(Arc::new(MaxTokensClampMiddleware::new(max_tokens, timeout)))
        }
        "header_inject" => {
            let up = parse_header_map(params.get("upstream_headers"));
            let resp = parse_header_map(params.get("response_headers"));
            Some(Arc::new(HeaderInjectMiddleware::new(up, resp, timeout)))
        }
        "content_filter" => {
            let block = parse_string_list(params.get("block_keywords"));
            let redact = parse_string_list(params.get("redact_keywords"));
            let replacement = params
                .get("replacement")
                .and_then(Value::as_str)
                .unwrap_or("[REDACTED]");
            Some(Arc::new(ContentFilterMiddleware::new(
                block,
                redact,
                replacement,
                timeout,
            )))
        }
        "request_audit_tag" => {
            let header = params
                .get("header_name")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(Arc::new(RequestAuditTagMiddleware::new(header, timeout)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct SlowMiddleware;

    impl DataPlaneMiddleware for SlowMiddleware {
        fn name(&self) -> &str {
            "slow_test_mw"
        }
        fn timeout(&self) -> Option<Duration> {
            Some(Duration::from_millis(15))
        }
        fn on_request<'a>(
            &'a self,
            _ctx: &'a mut MiddlewareContext,
            _body: &'a mut Value,
        ) -> HookFuture<'a> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                Ok(MiddlewareAction::Reject {
                    status: 500,
                    code: "never".to_string(),
                    message: "should have timed out".to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn test_timeout_fails_open_without_blocking_request() {
        let mut pipe = MiddlewarePipeline::new();
        pipe.push(Arc::new(SlowMiddleware));
        pipe.push(Arc::new(MaxTokensClampMiddleware::new(256, None)));

        let mut ctx = MiddlewareContext::new("req_1", "/v1/chat/completions", "gpt-4o", false);
        let mut body = json!({ "model": "gpt-4o", "max_tokens": 9999, "messages": [] });

        let action = pipe.run_on_request(&mut ctx, &mut body).await;
        assert_eq!(action, MiddlewareAction::Continue);
        assert_eq!(pipe.fail_open_count(), 1);
        // Subsequent middleware still ran after SlowMiddleware failed open
        assert_eq!(body["max_tokens"], 256);
    }

    #[tokio::test]
    async fn test_builtin_middlewares_all_five_stages() {
        let configs = vec![
            MiddlewareEntryConfig {
                kind: "system_prompt_inject".to_string(),
                enabled: true,
                timeout_ms: None,
                params: json!({ "prompt": "Be concise." }),
            },
            MiddlewareEntryConfig {
                kind: "max_tokens_clamp".to_string(),
                enabled: true,
                timeout_ms: None,
                params: json!({ "max_tokens": 128 }),
            },
            MiddlewareEntryConfig {
                kind: "content_filter".to_string(),
                enabled: true,
                timeout_ms: None,
                params: json!({
                    "block_keywords": ["FORBIDDEN_TOKEN"],
                    "redact_keywords": ["SECRET_VALUE"],
                    "replacement": "***"
                }),
            },
            MiddlewareEntryConfig {
                kind: "header_inject".to_string(),
                enabled: true,
                timeout_ms: None,
                params: json!({
                    "upstream_headers": { "x-custom-trace": "t1", "authorization": "evil" },
                    "response_headers": { "x-served-by": "ponyllm-mw" }
                }),
            },
            MiddlewareEntryConfig {
                kind: "request_audit_tag".to_string(),
                enabled: true,
                timeout_ms: None,
                params: json!({}),
            },
        ];

        let pipe = MiddlewarePipeline::from_configs(&configs);
        assert_eq!(pipe.len(), 5);

        let mut ctx = MiddlewareContext::new("req_2", "/v1/chat/completions", "m1", false);
        let mut body = json!({
            "model": "m1",
            "max_tokens": 2000,
            "messages": [{"role": "user", "content": "hello"}]
        });
        assert_eq!(
            pipe.run_on_request(&mut ctx, &mut body).await,
            MiddlewareAction::Continue
        );
        assert_eq!(body["max_tokens"], 128);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "Be concise.");

        assert_eq!(pipe.run_on_account(&mut ctx).await, MiddlewareAction::Continue);
        assert_eq!(ctx.metadata.get("mw_account_seen").map(String::as_str), Some("1"));

        ctx.provider_name = Some("p1".to_string());
        assert_eq!(
            pipe.run_on_provider(&mut ctx, &mut body).await,
            MiddlewareAction::Continue
        );
        // Safe header kept, forbidden `authorization` dropped
        assert_eq!(ctx.upstream_headers, vec![("x-custom-trace".to_string(), "t1".to_string())]);

        // SSE redaction
        let mut chunk = r#"{"delta":{"content":"leaked SECRET_VALUE here"}}"#.to_string();
        assert_eq!(
            pipe.run_on_sse_event(&mut ctx, &mut chunk).await,
            MiddlewareAction::Continue
        );
        assert!(chunk.contains("***") && !chunk.contains("SECRET_VALUE"));

        // Non-streaming response redaction + response headers
        let mut resp = json!({ "choices": [{ "message": { "content": "SECRET_VALUE" } }] });
        assert_eq!(
            pipe.run_on_response(&mut ctx, &mut resp).await,
            MiddlewareAction::Continue
        );
        assert_eq!(resp["choices"][0]["message"]["content"], "***");
        assert!(ctx.response_headers.iter().any(|(k, v)| k == "x-served-by" && v == "ponyllm-mw"));
        assert!(ctx.response_headers.iter().any(|(k, v)| k == "x-pony-mw-pipeline" && v == "active;provider=p1"));

        // Blocked keyword rejects cleanly
        let mut bad_body = json!({ "messages": [{"role": "user", "content": "contains forbidden_token"}] });
        let rej = pipe.run_on_request(&mut ctx, &mut bad_body).await;
        assert!(matches!(rej, MiddlewareAction::Reject { status: 400, .. }));
    }
}
