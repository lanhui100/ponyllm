//! Bidirectional outbound prompt masking and streaming response restoration (Item 4 / P1).
//!
//! Features:
//! 1. **Built-in & Custom Sensitive Detectors**: detects emails, IPv4 addresses,
//!    API keys/secrets (`sk-...`, `ghp_...`, `github_pat_...`, `AKIA...`), phone
//!    numbers, and custom regex rules (bounded via `RegexBuilder` size caps).
//! 2. **`Never mask` Whitelist**: exact case-insensitive exclusions (plus domain
//!    suffix matching scoped to `EMAIL`) guaranteed never to be masked.
//! 3. **Route-Consistent Deterministic Placeholders**: `<<PONY_<CAT>_<16HEX>>>`
//!    derived via SHA-256 over `(salt, category, original)` (64-bit digest with
//!    explicit collision disambiguation and per-process random fallback salt).
//! 4. **Streaming Delta Restoration (`StreamUnmasker`)**: buffers partial
//!    `<<PONY_...` prefixes across SSE token boundaries so split placeholders
//!    are seamlessly restored in real time across OpenAI Chat, Anthropic Messages,
//!    and OpenAI Responses SSE schemas.
//! 5. **Per-Key Force Masking**: `force_masking` on `GatewayKeyEntry` enforces
//!    masking for specific gateway keys even when global masking is disabled.

use crate::middleware::{DataPlaneMiddleware, HookFuture, MiddlewareAction, MiddlewareContext};
use dashmap::DashMap;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Placeholder opening and closing delimiters (unambiguous and LLM-friendly).
const PLACEHOLDER_PREFIX: &str = "<<PONY_";
const PLACEHOLDER_SUFFIX: &str = ">>";
/// Maximum length of a single placeholder token `<<PONY_<CAT>_<16HEX>(_N)?>>`.
const MAX_PLACEHOLDER_LEN: usize = 72;
/// Maximum number of concurrent in-flight masking sessions before oldest eviction.
const MAX_SESSIONS: usize = 4096;
/// TTL after which idle/abandoned masking sessions are pruned.
const SESSION_TTL: Duration = Duration::from_secs(15 * 60);

fn default_process_salt() -> &'static str {
    static SALT: OnceLock<String> = OnceLock::new();
    SALT.get_or_init(|| format!("pony-proc-{}", uuid::Uuid::new_v4().simple()))
}

/// Custom masking rule configured under `[gateway.masking]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomMaskRule {
    /// Category label used in placeholder, e.g. `"PROJECT"` -> `<<PONY_PROJECT_...>>`.
    pub category: String,
    /// Rust regex pattern to detect sensitive values.
    pub pattern: String,
}

/// Declarative configuration for outbound prompt masking (`[gateway.masking]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MaskingConfig {
    /// Enable masking globally for all inference requests (default: false).
    /// Even when `false`, individual gateway keys with `force_masking = true`
    /// still enforce masking.
    #[serde(default)]
    pub enabled: bool,
    /// Optional salt for deterministic placeholder hashing (preserves prompt-cache
    /// affinity across restarts while preventing rainbow-table reversal).
    /// When omitted, a random per-process CSPRNG salt is generated automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deterministic_salt: Option<String>,
    /// Built-in detector categories to enable. When empty, defaults to
    /// `["email", "ipv4", "api_key", "phone"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub builtins: Vec<String>,
    /// `Never mask` whitelist: literals (or domains for `email`) that must
    /// never be masked even if matched by a detector.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub never_mask: Vec<String>,
    /// Optional custom regex masking rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_rules: Vec<CustomMaskRule>,
}

impl MaskingConfig {
    /// Returns `true` when all fields equal their defaults (used by
    /// `skip_serializing_if` to keep TOML configs compact and avoid empty tables).
    pub fn is_default(&self) -> bool {
        !self.enabled
            && self.deterministic_salt.is_none()
            && self.builtins.is_empty()
            && self.never_mask.is_empty()
            && self.custom_rules.is_empty()
    }
}

#[derive(Debug, Clone)]
struct CompiledRule {
    category: String,
    regex: Regex,
}

/// Compiled masking engine shared across requests.
#[derive(Debug, Clone)]
pub struct MaskingEngine {
    salt: String,
    rules: Vec<CompiledRule>,
    never_mask_lower: Vec<String>,
}

fn compile_bounded_regex(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .size_limit(2 * 1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
}

impl MaskingEngine {
    pub fn from_config(cfg: &MaskingConfig) -> Self {
        let builtins: Vec<String> = if cfg.builtins.is_empty() {
            vec![
                "email".to_string(),
                "ipv4".to_string(),
                "api_key".to_string(),
                "phone".to_string(),
            ]
        } else {
            cfg.builtins.clone()
        };

        let mut rules = Vec::new();
        for b in &builtins {
            match b.trim().to_ascii_lowercase().as_str() {
                "api_key" | "secret" => {
                    if let Ok(re) = compile_bounded_regex(
                        r"\b(?:sk-[A-Za-z0-9_\-]{12,}|github_pat_[A-Za-z0-9_]{16,}|ghp_[A-Za-z0-9]{16,}|AKIA[0-9A-Z]{16})\b",
                    ) {
                        rules.push(CompiledRule {
                            category: "SECRET".to_string(),
                            regex: re,
                        });
                    }
                }
                "email" => {
                    if let Ok(re) = compile_bounded_regex(
                        r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b",
                    ) {
                        rules.push(CompiledRule {
                            category: "EMAIL".to_string(),
                            regex: re,
                        });
                    }
                }
                "ipv4" | "ip" => {
                    if let Ok(re) = compile_bounded_regex(
                        r"\b(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.){3}(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\b",
                    ) {
                        rules.push(CompiledRule {
                            category: "IP".to_string(),
                            regex: re,
                        });
                    }
                }
                "phone" => {
                    if let Ok(re) = compile_bounded_regex(
                        r"(?:\+\d{1,3}[\-\s]?)?\b(?:\d{3}[\-\s]\d{3}[\-\s]\d{4}|1[3-9]\d{9})\b",
                    ) {
                        rules.push(CompiledRule {
                            category: "PHONE".to_string(),
                            regex: re,
                        });
                    }
                }
                _ => {}
            }
        }

        for custom in &cfg.custom_rules {
            let cat: String = custom
                .category
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
                .to_ascii_uppercase();
            if cat.is_empty() || cat.len() > 24 {
                continue;
            }
            match compile_bounded_regex(&custom.pattern) {
                Ok(re) => rules.push(CompiledRule {
                    category: cat,
                    regex: re,
                }),
                Err(err) => {
                    tracing::warn!(
                        category = %custom.category,
                        error = %err,
                        "Invalid custom masking regex pattern; skipping"
                    );
                }
            }
        }

        let never_mask_lower = cfg
            .never_mask
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let salt = cfg
            .deterministic_salt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_process_salt().to_string());

        Self {
            salt,
            rules,
            never_mask_lower,
        }
    }

    fn is_whitelisted(&self, category: &str, matched: &str) -> bool {
        if self.never_mask_lower.is_empty() {
            return false;
        }
        let lower = matched.to_ascii_lowercase();
        let is_email = category.eq_ignore_ascii_case("EMAIL");
        self.never_mask_lower.iter().any(|w| {
            if lower == *w {
                return true;
            }
            if is_email {
                return lower.ends_with(&format!("@{w}")) || lower.ends_with(&format!(".{w}"));
            }
            false
        })
    }

    /// Compute a route-consistent deterministic placeholder `<<PONY_<CAT>_<16HEX>>>`.
    pub fn placeholder_for(&self, category: &str, original: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update(b":");
        hasher.update(category.as_bytes());
        hasher.update(b":");
        hasher.update(original.as_bytes());
        let digest = hasher.finalize();
        let hex16 = format!(
            "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
        );
        format!("{PLACEHOLDER_PREFIX}{category}_{hex16}{PLACEHOLDER_SUFFIX}")
    }

    pub fn new_session(&self) -> MaskingSession {
        MaskingSession {
            engine: self.clone(),
            placeholder_to_original: HashMap::new(),
        }
    }
}

/// Returns `true` only for verified large `data:<mime>;base64,<b64>` blobs (>64 KiB)
/// so attackers cannot bypass masking by prefixing arbitrary text with `"data:"`.
fn is_large_base64_data_uri(text: &str) -> bool {
    if text.len() <= 65_536 || !text.starts_with("data:") {
        return false;
    }
    let Some(comma) = text.get(..128).and_then(|head| head.find(",")) else {
        return false;
    };
    let header = &text[5..comma];
    if !header.ends_with(";base64") {
        return false;
    }
    // Sample the payload to confirm it consists strictly of base64 characters
    text[comma + 1..]
        .bytes()
        .take(512)
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\n' | b'\r'))
}

/// Locate all existing `<<PONY_...>>` placeholder byte spans in `s`.
fn find_placeholder_spans(s: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut cursor = 0;
    while let Some(rel) = s[cursor..].find(PLACEHOLDER_PREFIX) {
        let start = cursor + rel;
        let after = start + PLACEHOLDER_PREFIX.len();
        let limit = (start + MAX_PLACEHOLDER_LEN).min(s.len());
        if let Some(end_rel) = s[after..limit].find(PLACEHOLDER_SUFFIX) {
            let end = after + end_rel + PLACEHOLDER_SUFFIX.len();
            spans.push((start, end));
            cursor = end;
        } else {
            cursor = after;
        }
    }
    spans
}

fn overlaps_any(start: usize, end: usize, spans: &[(usize, usize)]) -> bool {
    spans.iter().any(|&(s, e)| start < e && end > s)
}

/// Request-scoped bidirectional masking dictionary (`placeholder -> original`).
#[derive(Debug, Clone)]
pub struct MaskingSession {
    engine: MaskingEngine,
    placeholder_to_original: HashMap<String, String>,
}

impl MaskingSession {
    fn register_placeholder(&mut self, category: &str, original: &str) -> String {
        let base = self.engine.placeholder_for(category, original);
        match self.placeholder_to_original.get(&base) {
            None => {
                self.placeholder_to_original
                    .insert(base.clone(), original.to_string());
                base
            }
            Some(existing) if existing == original => base,
            Some(_) => {
                // Explicit collision disambiguation: append `_2`, `_3`, ... before `>>`
                let stem = &base[..base.len() - PLACEHOLDER_SUFFIX.len()];
                let mut n = 2u32;
                loop {
                    let candidate = format!("{stem}_{n}{PLACEHOLDER_SUFFIX}");
                    match self.placeholder_to_original.get(&candidate) {
                        None => {
                            self.placeholder_to_original
                                .insert(candidate.clone(), original.to_string());
                            return candidate;
                        }
                        Some(existing) if existing == original => return candidate,
                        Some(_) => n += 1,
                    }
                }
            }
        }
    }

    /// Mask all sensitive matches in `text`, recording mappings for later restoration.
    pub fn mask_text(&mut self, text: &str) -> String {
        if text.is_empty() || self.engine.rules.is_empty() || is_large_base64_data_uri(text) {
            return text.to_string();
        }
        let mut current = text.to_string();
        let rules = self.engine.rules.clone();
        for rule in &rules {
            let existing_spans = find_placeholder_spans(&current);
            let mut next = String::with_capacity(current.len());
            let mut last_end = 0;
            let mut changed = false;

            for m in rule.regex.find_iter(&current) {
                let matched = m.as_str();
                if overlaps_any(m.start(), m.end(), &existing_spans)
                    || self.engine.is_whitelisted(&rule.category, matched)
                {
                    continue;
                }
                let ph = self.register_placeholder(&rule.category, matched);
                next.push_str(&current[last_end..m.start()]);
                next.push_str(&ph);
                last_end = m.end();
                changed = true;
            }
            if changed {
                next.push_str(&current[last_end..]);
                current = next;
            }
        }
        current
    }

    /// Mask prompt-bearing fields in an outbound request JSON payload while
    /// preserving protocol metadata, tool schemas, and URLs.
    pub fn mask_request_json(&mut self, val: &mut Value) {
        self.mask_json_inner(val, None);
    }

    fn mask_json_inner(&mut self, val: &mut Value, parent_key: Option<&str>) {
        // Never mask structural/protocol/schema/URL keys
        if let Some(k) = parent_key {
            if matches!(
                k,
                "model"
                    | "role"
                    | "type"
                    | "id"
                    | "object"
                    | "name"
                    | "url"
                    | "data"
                    | "parameters"
                    | "schema"
                    | "enum"
                    | "const"
                    | "pattern"
                    | "default"
                    | "tool_call_id"
                    | "call_id"
                    | "finish_reason"
                    | "stop_reason"
                    | "media_type"
                    | "encoding_format"
                    | "response_format"
                    | "tool_choice"
            ) {
                return;
            }
        }
        match val {
            Value::String(s) => {
                let masked = self.mask_text(s);
                if masked != *s {
                    *s = masked;
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    self.mask_json_inner(item, None);
                }
            }
            Value::Object(map) => {
                for (k, v) in map.iter_mut() {
                    self.mask_json_inner(v, Some(k.as_str()));
                }
            }
            _ => {}
        }
    }

    /// Single-pass left-to-right restoration of all known placeholders in `text`.
    /// Prevents non-deterministic chained replacement even if an original value
    /// contains another placeholder substring.
    pub fn unmask_text(&self, text: &str) -> String {
        if self.placeholder_to_original.is_empty() || !text.contains(PLACEHOLDER_PREFIX) {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        while let Some(rel) = text[cursor..].find(PLACEHOLDER_PREFIX) {
            let start = cursor + rel;
            out.push_str(&text[cursor..start]);
            let after = start + PLACEHOLDER_PREFIX.len();
            let limit = (start + MAX_PLACEHOLDER_LEN).min(text.len());
            if let Some(end_rel) = text[after..limit].find(PLACEHOLDER_SUFFIX) {
                let end = after + end_rel + PLACEHOLDER_SUFFIX.len();
                let token = &text[start..end];
                if let Some(orig) = self.placeholder_to_original.get(token) {
                    out.push_str(orig);
                } else {
                    out.push_str(token);
                }
                cursor = end;
            } else {
                out.push_str(PLACEHOLDER_PREFIX);
                cursor = after;
            }
        }
        out.push_str(&text[cursor..]);
        out
    }

    /// Restore all known placeholders in a non-streaming response JSON payload,
    /// handling JSON-serialized `arguments` strings safely without corrupting JSON.
    pub fn unmask_response_json(&self, val: &mut Value) {
        if self.placeholder_to_original.is_empty() {
            return;
        }
        self.unmask_json_inner(val, None);
    }

    fn unmask_json_inner(&self, val: &mut Value, parent_key: Option<&str>) {
        if let Some(k) = parent_key {
            if matches!(
                k,
                "id" | "object" | "model" | "role" | "type" | "finish_reason" | "stop_reason"
            ) {
                return;
            }
        }
        match val {
            Value::String(s) => {
                if !s.contains(PLACEHOLDER_PREFIX) {
                    return;
                }
                if parent_key == Some("arguments") {
                    // Tool call `arguments` is a JSON-encoded string: parse, unmask leaves,
                    // and re-serialize so quotes/backslashes/newlines stay valid JSON.
                    if let Ok(mut parsed_args) = serde_json::from_str::<Value>(s) {
                        self.unmask_json_inner(&mut parsed_args, None);
                        if let Ok(reencoded) = serde_json::to_string(&parsed_args) {
                            *s = reencoded;
                            return;
                        }
                    }
                }
                let restored = self.unmask_text(s);
                if restored != *s {
                    *s = restored;
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    self.unmask_json_inner(item, None);
                }
            }
            Value::Object(map) => {
                for (k, v) in map.iter_mut() {
                    self.unmask_json_inner(v, Some(k.as_str()));
                }
            }
            _ => {}
        }
    }

    pub fn mapping_count(&self) -> usize {
        self.placeholder_to_original.len()
    }
}

/// Streaming token-boundary unmasker for SSE deltas.
///
/// Holds back a minimal trailing suffix whenever a chunk ends with a partial
/// `<<PONY_...` prefix (e.g. `<`, `<<`, `<<PONY_EMAIL_a1b2`), flushing complete
/// restored text immediately as soon as the closing `>>` arrives or the token
/// can no longer match a placeholder.
#[derive(Debug, Default, Clone)]
pub struct StreamUnmasker {
    pending: String,
}

impl StreamUnmasker {
    pub fn new() -> Self {
        Self {
            pending: String::new(),
        }
    }

    /// Push a new delta chunk and return the safe, restored text ready to emit.
    pub fn push(&mut self, chunk: &str, session: &MaskingSession) -> String {
        if session.mapping_count() == 0 {
            return chunk.to_string();
        }
        self.pending.push_str(chunk);

        // First restore any complete placeholders already in `pending`.
        let restored = session.unmask_text(&self.pending);
        self.pending = restored;

        // Determine if `pending` ends with a potential partial placeholder prefix.
        let hold_from = find_trailing_partial_placeholder(&self.pending);
        if hold_from == self.pending.len() {
            std::mem::take(&mut self.pending)
        } else {
            let tail = self.pending.split_off(hold_from);
            let emit = std::mem::replace(&mut self.pending, tail);
            emit
        }
    }

    /// Flush any remaining buffered bytes at stream end.
    pub fn finish(&mut self, session: &MaskingSession) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let rem = std::mem::take(&mut self.pending);
        session.unmask_text(&rem)
    }
}

/// Returns the byte index in `s` where a trailing partial placeholder starts,
/// or `s.len()` if the entire string is safe to emit immediately.
fn find_trailing_partial_placeholder(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    // 1. Complete `<<PONY_` prefix present without closing `>>` within MAX_PLACEHOLDER_LEN
    if let Some(pos) = s.rfind(PLACEHOLDER_PREFIX) {
        let tail = &s[pos..];
        if tail.len() < MAX_PLACEHOLDER_LEN && !tail.contains(PLACEHOLDER_SUFFIX) {
            return pos;
        }
    }
    // 2. Partial prefix of `<<PONY_` at the very end (`<`, `<<`, `<<P`, ..., `<<PONY`)
    let prefix_bytes = PLACEHOLDER_PREFIX.as_bytes();
    let max_check = (prefix_bytes.len() - 1).min(s.len());
    for len in (1..=max_check).rev() {
        let start = s.len() - len;
        if s.is_char_boundary(start) && s.as_bytes()[start..] == prefix_bytes[..len] {
            return start;
        }
    }
    s.len()
}

struct PerRequestMaskState {
    session: MaskingSession,
    /// Separate `StreamUnmasker` per OpenAI choice index (index 0 for single-stream protocols).
    unmaskers: HashMap<usize, StreamUnmasker>,
    last_active: Instant,
}

impl PerRequestMaskState {
    fn new(session: MaskingSession) -> Self {
        Self {
            session,
            unmaskers: HashMap::new(),
            last_active: Instant::now(),
        }
    }

    fn push_channel(&mut self, channel: usize, chunk: &str) -> String {
        self.last_active = Instant::now();
        let unmasker = self.unmaskers.entry(channel).or_default();
        unmasker.push(chunk, &self.session)
    }

    fn finish_channel(&mut self, channel: usize) -> String {
        self.last_active = Instant::now();
        let unmasker = self.unmaskers.entry(channel).or_default();
        unmasker.finish(&self.session)
    }
}

impl std::fmt::Debug for BidirectionalMaskingMiddleware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BidirectionalMaskingMiddleware")
            .field("global_enabled", &self.global_enabled)
            .field("force_mask_key_count", &self.force_mask_key_ids.len())
            .field("active_sessions", &self.sessions.len())
            .finish()
    }
}

/// Data-plane middleware providing bidirectional outbound prompt masking and
/// real-time streaming response restoration.
pub struct BidirectionalMaskingMiddleware {
    global_enabled: bool,
    force_mask_key_ids: HashSet<String>,
    engine: MaskingEngine,
    /// Per-request active masking sessions keyed by `MiddlewareContext.request_id`.
    sessions: DashMap<String, PerRequestMaskState>,
}

impl BidirectionalMaskingMiddleware {
    pub fn new(cfg: &MaskingConfig, force_mask_key_ids: HashSet<String>) -> Self {
        Self {
            global_enabled: cfg.enabled,
            force_mask_key_ids,
            engine: MaskingEngine::from_config(cfg),
            sessions: DashMap::new(),
        }
    }

    /// Returns `true` if masking can ever be active (globally or for at least one key).
    pub fn has_any_scope(&self) -> bool {
        self.global_enabled || !self.force_mask_key_ids.is_empty()
    }

    fn is_active_for_key(&self, key_id: Option<&str>) -> bool {
        if self.global_enabled {
            return true;
        }
        key_id.is_some_and(|id| self.force_mask_key_ids.contains(id))
    }

    /// Prune expired/idle sessions first; if still over `MAX_SESSIONS`, evict only
    /// the oldest 10% of entries so active concurrent streams are never wiped.
    fn evict_stale_sessions(&self) {
        let now = Instant::now();
        self.sessions
            .retain(|_, v| now.duration_since(v.last_active) < SESSION_TTL);
        if self.sessions.len() >= MAX_SESSIONS {
            let mut ages: Vec<(String, Instant)> = self
                .sessions
                .iter()
                .map(|r| (r.key().clone(), r.value().last_active))
                .collect();
            ages.sort_by_key(|(_, ts)| *ts);
            let to_remove = (ages.len() / 10).max(1);
            for (k, _) in ages.into_iter().take(to_remove) {
                self.sessions.remove(&k);
            }
        }
    }
}

impl DataPlaneMiddleware for BidirectionalMaskingMiddleware {
    fn name(&self) -> &'static str {
        "bidirectional_masking"
    }

    fn on_account<'a>(&'a self, ctx: &'a mut MiddlewareContext) -> HookFuture<'a> {
        Box::pin(async move {
            if self.is_active_for_key(ctx.gateway_key_id.as_deref()) {
                ctx.metadata
                    .insert("masking_active".to_string(), "1".to_string());
            }
            Ok(MiddlewareAction::Continue)
        })
    }

    fn on_provider<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        upstream_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let active = ctx
                .metadata
                .get("masking_active")
                .is_some_and(|v| v == "1")
                || self.is_active_for_key(ctx.gateway_key_id.as_deref());
            if !active {
                return Ok(MiddlewareAction::Continue);
            }
            // Idempotency guard across upstream failover retries on the same request_id
            if ctx.metadata.get("masking_done").is_some_and(|v| v == "1") {
                return Ok(MiddlewareAction::Continue);
            }

            if self.sessions.len() >= MAX_SESSIONS {
                self.evict_stale_sessions();
            }

            let mut session = self
                .sessions
                .get(&ctx.request_id)
                .map(|r| r.session.clone())
                .unwrap_or_else(|| self.engine.new_session());

            session.mask_request_json(upstream_body);
            ctx.metadata
                .insert("masking_done".to_string(), "1".to_string());

            if session.mapping_count() > 0 {
                ctx.metadata.insert(
                    "masking_count".to_string(),
                    session.mapping_count().to_string(),
                );
                self.sessions
                    .insert(ctx.request_id.clone(), PerRequestMaskState::new(session));
            }
            Ok(MiddlewareAction::Continue)
        })
    }

    fn on_sse_event<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        event_data: &'a mut String,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let Some(mut entry) = self.sessions.get_mut(&ctx.request_id) else {
                return Ok(MiddlewareAction::Continue);
            };
            let Ok(mut parsed) = serde_json::from_str::<Value>(event_data) else {
                return Ok(MiddlewareAction::Continue);
            };

            let state = entry.value_mut();
            let mut modified = false;
            let mut remove_session = false;

            // 1. OpenAI Chat Completions SSE: choices[].delta.content / finish_reason
            if let Some(choices) = parsed.get_mut("choices").and_then(Value::as_array_mut) {
                let mut any_finished = false;
                for (arr_idx, ch) in choices.iter_mut().enumerate() {
                    let channel = ch
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(arr_idx);
                    let choice_finished = ch
                        .get("finish_reason")
                        .and_then(Value::as_str)
                        .is_some();

                    if let Some(content) = ch
                        .get("delta")
                        .and_then(|d| d.get("content"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    {
                        let session_ref = &state.session;
                        let unmasker = state.unmaskers.entry(channel).or_default();
                        state.last_active = Instant::now();
                        let restored = unmasker.push(&content, session_ref);
                        if let Some(slot) = ch.get_mut("delta").and_then(|d| d.get_mut("content")) {
                            *slot = Value::String(restored);
                            modified = true;
                        }
                    }

                    if choice_finished {
                        any_finished = true;
                        let session_ref = &state.session;
                        let tail = state
                            .unmaskers
                            .entry(channel)
                            .or_default()
                            .finish(session_ref);
                        if !tail.is_empty() {
                            if !ch.get("delta").is_some_and(Value::is_object) {
                                ch["delta"] = json!({});
                            }
                            if let Some(delta_obj) =
                                ch.get_mut("delta").and_then(Value::as_object_mut)
                            {
                                let existing = delta_obj
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                delta_obj.insert(
                                    "content".to_string(),
                                    Value::String(format!("{existing}{tail}")),
                                );
                                modified = true;
                            }
                        }
                    }
                }
                if any_finished && choices.len() <= 1 {
                    remove_session = true;
                }
            }

            // 2. Anthropic Messages SSE: content_block_delta / content_block_stop / message_stop
            let event_type = parsed
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(text) = parsed
                .get("delta")
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                let restored = state.push_channel(0, &text);
                if let Some(slot) = parsed.get_mut("delta").and_then(|d| d.get_mut("text")) {
                    *slot = Value::String(restored);
                    modified = true;
                }
            }
            if matches!(
                event_type.as_deref(),
                Some("content_block_stop") | Some("message_stop")
            ) {
                let tail = state.finish_channel(0);
                if !tail.is_empty() {
                    // Preserve any remaining non-placeholder trailing fragment cleanly
                    parsed["delta"] = json!({ "type": "text_delta", "text": tail });
                    modified = true;
                }
                if event_type.as_deref() == Some("message_stop") {
                    remove_session = true;
                }
            }

            // 3. OpenAI Responses SSE: response.output_text.delta / done / response.completed
            match event_type.as_deref() {
                Some("response.output_text.delta") => {
                    if let Some(delta_s) = parsed
                        .get("delta")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    {
                        let restored = state.push_channel(0, &delta_s);
                        parsed["delta"] = Value::String(restored);
                        modified = true;
                    }
                }
                Some("response.output_text.done") => {
                    let _ = state.finish_channel(0);
                    if let Some(full_text) = parsed
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    {
                        parsed["text"] = Value::String(state.session.unmask_text(&full_text));
                        modified = true;
                    }
                }
                Some("response.completed") => {
                    let _ = state.finish_channel(0);
                    if let Some(resp_obj) = parsed.get_mut("response") {
                        state.session.unmask_response_json(resp_obj);
                        modified = true;
                    }
                    remove_session = true;
                }
                _ => {}
            }

            drop(entry);
            if remove_session {
                self.sessions.remove(&ctx.request_id);
            }

            if modified {
                if let Ok(serialized) = serde_json::to_string(&parsed) {
                    *event_data = serialized;
                }
            }
            Ok(MiddlewareAction::Continue)
        })
    }

    fn on_response<'a>(
        &'a self,
        ctx: &'a mut MiddlewareContext,
        response_body: &'a mut Value,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            // For streaming responses (`response_body == Value::Null`), keep session alive
            // for `on_sse_event` and only attach the indicator header.
            if response_body.is_null() {
                if let Some(cnt) = ctx.metadata.get("masking_count") {
                    ctx.add_response_header("x-pony-masked-entities", cnt.clone());
                }
                return Ok(MiddlewareAction::Continue);
            }
            if let Some((_, state)) = self.sessions.remove(&ctx.request_id) {
                state.session.unmask_response_json(response_body);
                if state.session.mapping_count() > 0 {
                    ctx.add_response_header(
                        "x-pony-masked-entities",
                        state.session.mapping_count().to_string(),
                    );
                }
            }
            Ok(MiddlewareAction::Continue)
        })
    }
}

/// Build an optional `BidirectionalMaskingMiddleware` from gateway config and
/// per-key `force_masking` flags. Returns `None` when neither global masking
/// nor any key's `force_masking` is enabled (zero overhead).
pub fn build_masking_middleware(
    cfg: &MaskingConfig,
    force_mask_key_ids: HashSet<String>,
) -> Option<Arc<dyn DataPlaneMiddleware>> {
    let mw = BidirectionalMaskingMiddleware::new(cfg, force_mask_key_ids);
    if mw.has_any_scope() {
        Some(Arc::new(mw))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_deterministic_placeholders_and_never_mask_whitelist() {
        let cfg = MaskingConfig {
            enabled: true,
            deterministic_salt: Some("unit-salt".to_string()),
            builtins: vec!["email".into(), "ipv4".into(), "api_key".into()],
            never_mask: vec!["example.com".into(), "127.0.0.1".into()],
            custom_rules: vec![],
        };
        let engine = MaskingEngine::from_config(&cfg);
        let mut s1 = engine.new_session();
        let mut s2 = engine.new_session();

        let input = "Email alice@corp.io and bob@example.com from 10.20.30.40 via 127.0.0.1 with sk-prod_secret_1234567890";
        let m1 = s1.mask_text(input);
        let m2 = s2.mask_text(input);

        // Route-consistent deterministic placeholders across sessions
        assert_eq!(m1, m2);
        // Sensitive items masked
        assert!(!m1.contains("alice@corp.io"));
        assert!(!m1.contains("10.20.30.40"));
        assert!(!m1.contains("sk-prod_secret_1234567890"));
        assert!(m1.contains("<<PONY_EMAIL_"));
        assert!(m1.contains("<<PONY_IP_"));
        assert!(m1.contains("<<PONY_SECRET_"));
        // Whitelisted items preserved verbatim
        assert!(m1.contains("bob@example.com"));
        assert!(m1.contains("127.0.0.1"));

        // Exact bidirectional restoration
        assert_eq!(s1.unmask_text(&m1), input);
    }

    #[test]
    fn test_stream_unmasker_handles_split_placeholder_across_chunks() {
        let cfg = MaskingConfig {
            enabled: true,
            deterministic_salt: Some("s".to_string()),
            builtins: vec!["email".into()],
            never_mask: vec![],
            custom_rules: vec![],
        };
        let engine = MaskingEngine::from_config(&cfg);
        let mut session = engine.new_session();
        let masked = session.mask_text("Contact alice@corp.io now");
        // Split the masked text into tiny 3-byte chunks (splitting <<PONY_EMAIL_...>> across 8+ chunks!)
        let mut unmasker = StreamUnmasker::new();
        let mut reassembled = String::new();
        for chunk in masked.as_bytes().chunks(3) {
            let piece = std::str::from_utf8(chunk).unwrap();
            reassembled.push_str(&unmasker.push(piece, &session));
        }
        reassembled.push_str(&unmasker.finish(&session));
        assert_eq!(reassembled, "Contact alice@corp.io now");
    }

    #[test]
    fn test_per_key_force_masking_scope() {
        let cfg = MaskingConfig {
            enabled: false,
            ..Default::default()
        };
        let mut forced = HashSet::new();
        forced.insert("key-strict".to_string());
        let mw = BidirectionalMaskingMiddleware::new(&cfg, forced);
        assert!(mw.has_any_scope());
        assert!(mw.is_active_for_key(Some("key-strict")));
        assert!(!mw.is_active_for_key(Some("key-normal")));
        assert!(!mw.is_active_for_key(None));
    }

    #[test]
    fn test_mask_request_json_preserves_protocol_and_schema_fields() {
        let cfg = MaskingConfig {
            enabled: true,
            ..Default::default()
        };
        let engine = MaskingEngine::from_config(&cfg);
        let mut session = engine.new_session();
        let mut req = json!({
            "model": "sk-model-123456789012345",
            "tools": [{"type": "function", "function": {"name": "send_email", "parameters": {"type": "object"}}}],
            "messages": [{"role": "user", "content": "My email is ceo@acme.io"}]
        });
        session.mask_request_json(&mut req);
        assert_eq!(req["model"], "sk-model-123456789012345");
        assert_eq!(req["tools"][0]["function"]["name"], "send_email");
        assert!(!req["messages"][0]["content"].as_str().unwrap().contains("ceo@acme.io"));
    }

    #[test]
    fn test_json_safe_tool_arguments_restoration_and_cross_rule_span_protection() {
        let cfg = MaskingConfig {
            enabled: true,
            deterministic_salt: Some("tool-salt".to_string()),
            builtins: vec!["email".into()],
            never_mask: vec![],
            custom_rules: vec![
                // Custom rule matching hex digits should NOT corrupt an earlier email placeholder!
                CustomMaskRule {
                    category: "HEX".to_string(),
                    pattern: r"[0-9a-f]{8}".to_string(),
                },
                CustomMaskRule {
                    category: "QUOTED".to_string(),
                    pattern: r#"SECRET_"[^"]+""#.to_string(),
                },
            ],
        };
        let engine = MaskingEngine::from_config(&cfg);
        let mut session = engine.new_session();
        let masked = session.mask_text(r#"Send to alice@corp.io with SECRET_"val""#);
        assert!(masked.contains("<<PONY_EMAIL_"));
        assert!(masked.contains("<<PONY_QUOTED_"));
        // Verify email placeholder was NOT double-masked by the HEX rule
        assert!(!masked.contains("<<PONY_HEX_"));

        let quoted_ph = session
            .placeholder_to_original
            .iter()
            .find(|(_, v)| v.starts_with("SECRET_"))
            .map(|(k, _)| k.clone())
            .unwrap();
        let mut resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "submit",
                            "arguments": format!("{{\"token\":\"{quoted_ph}\"}}")
                        }
                    }]
                }
            }]
        });
        session.unmask_response_json(&mut resp);
        let args_str = resp["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let parsed_args: Value = serde_json::from_str(args_str).expect("must remain valid JSON");
        assert_eq!(parsed_args["token"], r#"SECRET_"val""#);
    }
}
