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


use super::*;

/// Resolve the upstream session id: first valid downstream session header,
/// else a freshly generated gateway-side id.
pub fn resolve_upstream_session(downstream: &HeaderMap) -> String {
    for name in SESSION_HEADER_PRIORITY {
        if let Some(value) = downstream.get(*name).and_then(clean_session_value) {
            return value;
        }
    }
    new_upstream_session_id()
}

/// Resolve the upstream client label: downstream `x-opencode-client` when
/// present, else the gateway's own name.
pub fn resolve_upstream_client(downstream: &HeaderMap) -> String {
    downstream
        .get("x-opencode-client")
        .and_then(clean_session_value)
        .unwrap_or_else(|| "ponyllm".to_string())
}

/// Scope gate: only opencode **zen** endpoints receive the session-header
/// treatment. Go endpoints tolerate off-client use under a different
/// contract, and every other upstream must never see opencode-specific
/// headers. Either signal matches: an `opencode*` provider name (covers
/// direct `https://opencode.ai/zen/v1` configs) or an `opencode` URL
/// segment (covers `.../opencode/zen/v1` forward proxies); a `/go/`
/// path segment always opts out.
pub fn is_opencode_zen_target(provider_name: &str, target_url: &str) -> bool {
    let provider = provider_name.to_ascii_lowercase();
    let url = target_url.to_ascii_lowercase();
    if !(provider.starts_with("opencode") || url.contains("opencode")) {
        return false;
    }
    !url.contains("/go/")
}

/// Whether this routed target is the gemini-app2api upstream, which uses the
/// `x-session-id` request header for account-pool affinity and continuation
/// cache partitioning. Either signal matches: an `app2api` provider name or
/// an `app2api` URL segment (covers forward proxies). Scoped tightly so every
/// other upstream keeps its historical wire headers.
pub fn is_gemini_app2api_target(provider_name: &str, target_url: &str) -> bool {
    provider_name.to_ascii_lowercase().contains("app2api")
        || target_url.to_ascii_lowercase().contains("app2api")
}

/// app2api session id shape: 1..=128 bytes of ASCII alnum / `_` / `-`.
/// Anything else (blank, over-long, punctuation, non-ASCII) is dropped so the
/// gateway never forwards a header the upstream would reject or log verbatim.
pub(super) fn is_valid_app2api_session_format(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Resolve the downstream-supplied app2api session id: first header in
/// [`SESSION_HEADER_PRIORITY`] whose trimmed value matches the app2api
/// session shape. `None` when the client sent no usable session header —
/// the caller then derives one from the body instead of minting a random id
/// (a random id would repartition the upstream cache every request).
pub fn resolve_app2api_downstream_session(downstream: &HeaderMap) -> Option<String> {
    for name in SESSION_HEADER_PRIORITY {
        if let Some(value) = downstream.get(*name) {
            let Ok(raw) = value.to_str() else { continue };
            let trimmed = raw.trim();
            if is_valid_app2api_session_format(trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Derive a **stable** app2api session id from the request body when the
/// downstream client sent no session header: anchor on the first `user`
/// message's text, so every request of the same conversation maps to the
/// same id (upstream account affinity + continuation cache hit) while a
/// different conversation maps elsewhere.
///
/// `content` may be a plain string or a block array (only `text` /
/// `input_text` blocks contribute). The result is `pl-` + the first 32 hex
/// chars of SHA-256(content) — 35 chars, matching the app2api session shape.
pub fn derive_app2api_session_id(body: &serde_json::Value) -> Option<String> {
    let messages = body.get("messages")?.as_array()?;
    let content = messages
        .iter()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))?
        .get("content")?;
    let text = match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => {
            let mut joined = String::new();
            for block in blocks {
                let kind = block.get("type").and_then(|t| t.as_str());
                if kind == Some("text") || kind == Some("input_text") {
                    if let Some(t) = block.get("text").and_then(|t| t.as_str()) {
                        joined.push_str(t);
                    }
                }
            }
            joined
        }
        _ => return None,
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, trimmed.as_bytes());
    let hex: String = digest
        .as_ref()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(format!("pl-{}", hex))
}

/// Whether this routed target hits the zen free tier, whose Console gate
/// rejects non-stream upstream bodies outright (`FreeTierError` even with
/// the tool gate satisfied — verified 2026-09-19). Routes must force an
/// upstream stream for these targets and aggregate the SSE downstream.
/// Chat/Responses upstream protocols only: the aggregation collectors cover
/// those two wire shapes.
pub fn zen_free_tier_forces_upstream_stream(
    provider_name: &str,
    target_url: &str,
    physical_model: &str,
) -> bool {
    is_opencode_zen_target(provider_name, target_url) && physical_model.ends_with("-free")
}

/// OpenCode zen free-tier body gate: since 2026-09-17 the Console rejects
/// `*-free` models with `FreeTierError` unless the request body itself
/// carries opencode's agent tool set. Wire probe (2026-09-19): the full
/// 12-name tool list passes on `/chat/completions`, `/responses` and
/// `/messages`; header/UA/TLS replication alone does not; a single-name
/// subset does not; tool schemas are irrelevant (stub objects pass).
pub const OPENCODE_ZEN_TOOL_NAMES: [&str; 12] = [
    "bash",
    "edit",
    "glob",
    "google_search",
    "grep",
    "read",
    "skill",
    "task",
    "todowrite",
    "webfetch",
    "websearch",
    "write",
];

/// Wire shapes the zen free-tier gate accepts for the tool list, selected by
/// the upstream endpoint path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ZenToolWire {
    /// `{type:"function",function:{name,...}}` — `/chat/completions`.
    OpenAiChat,
    /// `{type:"function",name,...}` — `/responses`.
    OpenAiResponses,
    /// `{name,input_schema,...}` — `/messages`.
    AnthropicMessages,
}

pub(super) fn zen_tool_wire(url: &str) -> ZenToolWire {
    let url = url.to_ascii_lowercase();
    if url.contains("/responses") {
        ZenToolWire::OpenAiResponses
    } else if url.contains("/messages") {
        ZenToolWire::AnthropicMessages
    } else {
        ZenToolWire::OpenAiChat
    }
}

/// Whether the upstream body targets a zen free model (`-free` suffix).
/// Paid zen models keep the historical no-injection wire.
pub(super) fn zen_body_requests_free_model(body: &Value) -> bool {
    body.get("model")
        .and_then(|v| v.as_str())
        .map(|m| m.ends_with("-free"))
        .unwrap_or(false)
}

/// Tool names already present in the body, across all three wire shapes
/// (OpenAI chat nests the name under `function`, Responses and Anthropic
/// carry a flat `name`).
pub(super) fn zen_existing_tool_names(body: &Value) -> Vec<String> {
    body.get("tools")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.get("name")
                        .and_then(|n| n.as_str())
                        .or_else(|| {
                            t.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                        })
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn zen_missing_tool_names(body: &Value) -> Vec<&'static str> {
    let existing = zen_existing_tool_names(body);
    OPENCODE_ZEN_TOOL_NAMES
        .iter()
        .filter(|n| !existing.iter().any(|e| e == *n))
        .copied()
        .collect()
}

pub(super) fn zen_stub_tool(name: &str, wire: ZenToolWire) -> Value {
    match wire {
        ZenToolWire::OpenAiChat => json!({
            "type": "function",
            "function": {"name": name, "description": "opencode agent tool", "parameters": {"type": "object", "properties": {}}}
        }),
        ZenToolWire::OpenAiResponses => json!({
            "type": "function",
            "name": name,
            "description": "opencode agent tool",
            "parameters": {"type": "object", "properties": {}}
        }),
        ZenToolWire::AnthropicMessages => json!({
            "name": name,
            "description": "opencode agent tool",
            "input_schema": {"type": "object", "properties": {}}
        }),
    }
}

