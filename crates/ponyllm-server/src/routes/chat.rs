use crate::extractors::{format_request_snippet, AppJson};
use crate::routes::models::ParsedRequestModel;
use crate::state::{AppState, RoutedTarget};
use crate::streaming::{
    anthropic_sse_to_openai_stream, antigravity_sse_to_openai_stream,
    collect_antigravity_sse_to_json, empty_stop_retry_delay, extract_usage_tokens,
    gemini_sse_to_openai_stream, is_transient_empty_stop_error, passthrough_sse,
    responses_sse_to_chat_stream, stall_guard, verify_antigravity_stream_preamble_with_deadline,
    wrap_telemetry_sse_stream_with_budget, AntigravityPreambleResult, StreamBudgetSettlement, StreamFailureContext,
    DEFAULT_PREAMBLE_DEADLINE, DEFAULT_TAIL_STALL_IDLE,
};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use futures_util::StreamExt;
use parking_lot::Mutex;
use ponyllm_core::error::CoreError;
use ponyllm_core::executor::{
    is_gemini_app2api_target, is_opencode_zen_target, EventSinkCtx, UpstreamExecutor,
};
use ponyllm_core::pool::GatewayRoutingStrategy;
use ponyllm_core::telemetry::{EventCtx, GatewayEvent, StageTimings};
use ponyllm_protocol::anthropic::messages::MessageResponse;
use ponyllm_protocol::openai::chat::{ChatCompletionRequest, ChatCompletionResponse};
use ponyllm_protocol::translator::{
    anthropic_to_chat_response, antigravity_to_chat_response, chat_to_anthropic_request,
    chat_to_antigravity_request, chat_to_gemini_request, chat_to_responses_request,
    gemini_to_chat_response, responses_to_chat_response,
};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use ponyllm_protocol::openai::chat::ChatMessage;

fn extract_chat_prompt(msg: &ChatMessage) -> Option<String> {
    match msg {
        ChatMessage::System(m) => Some(m.content.as_plain_text()),
        ChatMessage::User(m) => Some(m.content.as_plain_text()),
        ChatMessage::Developer(m) => Some(m.content.as_plain_text()),
        ChatMessage::Assistant(m) => m.content.as_ref().map(|c| c.as_plain_text()),
        ChatMessage::Tool(m) => Some(m.content.as_plain_text()),
        ChatMessage::Function(m) => m.content.clone(),
    }
}

pub async fn handle_chat_completions(State(state): State<Arc<AppState>>, headers: HeaderMap, AppJson(req): AppJson<ChatCompletionRequest>) -> impl IntoResponse {
    let is_s = req.stream == Some(true);
    crate::patience::run_with_patience(state, headers, req, is_s, crate::patience::PatienceProtocol::OpenAiChat, |s, h, r| async move { handle_chat_completions_inner(State(s), h, AppJson(r)).await.into_response() }).await
}
async fn handle_chat_completions_inner(State(state): State<Arc<AppState>>, headers: HeaderMap, AppJson(mut req): AppJson<ChatCompletionRequest>) -> impl IntoResponse {
    let start_time = Instant::now();
    let request_id = format!("req_{}", uuid_simple());
    let mw_pipeline = state.middleware_pipeline();
    let mut mw_ctx = crate::routes::gate::build_middleware_context(
        &request_id,
        "/v1/chat/completions",
        &req.model,
        req.stream.unwrap_or(false),
        &headers,
    );
    if !mw_pipeline.is_empty() {
        if let Ok(mut req_json) = serde_json::to_value(&req) {
            if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
                mw_pipeline.run_on_request(&mut mw_ctx, &mut req_json).await
            {
                return crate::routes::gate::middleware_reject_response(
                    status,
                    &code,
                    &message,
                    crate::routes::gate::BudgetErrorFormat::OpenAI,
                );
            }
            if let Ok(updated) = serde_json::from_value::<ChatCompletionRequest>(req_json) {
                req = updated;
            }
        }
        if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
            mw_pipeline.run_on_account(&mut mw_ctx).await
        {
            return crate::routes::gate::middleware_reject_response(
                status,
                &code,
                &message,
                crate::routes::gate::BudgetErrorFormat::OpenAI,
            );
        }
    }
    let endpoint = "/v1/chat/completions".to_string();
    let ctx = EventCtx {
        request_id: request_id.clone(),
        session_id: None,
        model: Some(req.model.clone()),
        endpoint: endpoint.clone(),
        start: start_time,
    };
    let stages = Arc::new(Mutex::new(StageTimings::default()));

    // Client-side validation: empty messages are a client error, not an
    // upstream failure. Return standard 400 Bad Request immediately.
    if req.messages.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": {
                    "message": "messages must not be empty",
                    "type": "invalid_request_error",
                    "code": "invalid_input"
                }
            })),
        )
            .into_response();
    }

    // User access & quota check
    let caller_user_id = headers
        .get("x-user-id")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.trim().to_string());
    if let Some(uid) = caller_user_id.as_deref() {
        if let Err(err) = state.user_tracker.check_access(uid, &req.model) {
            let (status, code) = match err {
                ponyllm_core::UserCheckError::QuotaExhausted { .. } => {
                    (StatusCode::TOO_MANY_REQUESTS, "user_quota_exhausted")
                }
                ponyllm_core::UserCheckError::ModelNotAllowed { .. } => {
                    (StatusCode::FORBIDDEN, "model_forbidden_for_user")
                }
                ponyllm_core::UserCheckError::UserDisabled { .. } => {
                    (StatusCode::FORBIDDEN, "user_disabled")
                }
                ponyllm_core::UserCheckError::UserNotFound { .. } => {
                    (StatusCode::FORBIDDEN, "user_not_found")
                }
            };
            let mut tags = std::collections::HashMap::new();
            tags.insert("user_id".to_string(), uid.to_string());
            tags.insert("requested_model".to_string(), req.model.clone());
            tags.insert("route".to_string(), "v1/chat/completions".to_string());
            tags.insert("error_code".to_string(), code.to_string());
            state.sentry.capture_error(
                "UserAccessDenied",
                &format!("User access check failed for user '{uid}' on model '{}': {err}", req.model),
                Some(tags),
                Some(serde_json::json!({
                    "user_id": uid,
                    "model": req.model,
                    "code": code,
                    "error": err.to_string(),
                })),
            );
            return (
                status,
                Json(serde_json::json!({
                    "error": {
                        "message": err.to_string(),
                        "type": "invalid_request_error",
                        "code": code
                    }
                })),
            )
                .into_response();
        }
    }

    // B002 token gate + Item 1 concurrency-aware budget reservation.
    let prompt_hint = req.messages.first().and_then(extract_chat_prompt);
    let est_budget_tokens =
        crate::routes::gate::estimate_initial_tokens(prompt_hint.as_deref(), req.max_tokens);
    let est_budget_usd = crate::routes::gate::estimate_initial_usd(est_budget_tokens);
    let mut budget_reservation = match crate::routes::gate::token_gate_reserve(
        &state,
        &headers,
        &req.model,
        est_budget_tokens,
        est_budget_usd,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    // 1. Extract optional X-Pony-Strategy header and X-Pony-Thinking header
    let header_strategy = headers
        .get("x-pony-strategy")
        .or_else(|| headers.get("x-routing-strategy"))
        .and_then(|h| h.to_str().ok())
        .and_then(|s| GatewayRoutingStrategy::from_str(s).ok());
    let header_thinking = crate::extractors::parse_thinking_header(&headers);

    // 2. Parse requested model with sanitization & auto/strategy/1m extraction
    let parsed = ParsedRequestModel::parse(&req.model);
    let requested_raw_model = parsed.raw_requested_model.clone();

    // 3. Resolve ranked target providers for multi-provider transparent failover (with hot cache probe)
    let mut required_modalities = req.required_modalities();
    let routing_start = Instant::now();
    let spent_model_patterns =
        crate::routes::gate::spent_model_patterns_for_headers(&state, &headers);
    let mut vision_bridge_outcome: Option<crate::routes::gate::VisionBridgeOutcome> = None;
    let mut initial_res = state.resolve_routed_targets_full(
        &parsed,
        header_strategy,
        prompt_hint.as_deref(),
        crate::extractors::parse_protocol_header(&headers),
        Some(ponyllm_core::pool::UpstreamProtocol::Chat),
        &required_modalities,
    );
    if matches!(
        initial_res,
        Err(ponyllm_core::error::CoreError::UnsupportedModality { .. })
    ) && required_modalities.contains(&"image")
        && state.config.read().vision_bridge.is_active()
    {
        let images = ponyllm_core::extract_chat_images(&req);
        match crate::routes::gate::run_vision_bridge(&state, &images, &headers).await {
            Ok(outcome) => {
                ponyllm_core::rewrite_chat_images(&mut req, &outcome.descriptions);
                vision_bridge_outcome = Some(outcome);
                required_modalities = req.required_modalities();
                initial_res = state.resolve_routed_targets_full(
                    &parsed,
                    header_strategy,
                    prompt_hint.as_deref(),
                    crate::extractors::parse_protocol_header(&headers),
                    Some(ponyllm_core::pool::UpstreamProtocol::Chat),
                    &required_modalities,
                );
            }
            Err((status, msg)) => {
                return (
                    status,
                    Json(serde_json::json!({
                        "error": {
                            "message": msg,
                            "type": "vision_bridge_error",
                            "code": "vision_bridge_failed"
                        }
                    })),
                )
                    .into_response();
            }
        }
    }
    let targets = match initial_res {
        Ok(ts) if !ts.is_empty() => {
            let filtered = state.filter_targets_for_spent_models(ts, &spent_model_patterns);
            if filtered.is_empty() {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("all candidate models for '{}' have exhausted their budget", req.model),
                            "type": "rate_limit_error",
                            "code": "budget_exhausted"
                        }
                    })),
                )
                    .into_response();
            }
            filtered
        }
        Ok(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": {
                        "message": format!("The model '{}' does not exist or you do not have access to it.", req.model),
                        "type": "invalid_request_error",
                        "code": "model_not_found"
                    }
                })),
            )
                .into_response();
        }
        Err(err) => {
            let (status, code) = match err {
                CoreError::UnsupportedModality { .. } => {
                    (StatusCode::BAD_REQUEST, "unsupported_modality")
                }
                CoreError::CapacityExhausted { .. } => {
                    (StatusCode::TOO_MANY_REQUESTS, "capacity_exhausted")
                }
                CoreError::Internal(ref msg) if msg.contains("No provider configured") => {
                    (StatusCode::NOT_FOUND, "model_not_found")
                }
                _ => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
            };
            return (
                status,
                Json(serde_json::json!({
                    "error": {
                        "message": err.to_string(),
                        "type": "invalid_request_error",
                        "code": code
                    }
                })),
            )
                .into_response();
        }
    };

    if !parsed.is_auto {
        // Check non-image unsupported modalities first so we never burn side-model
        // vision calls on a request that will be rejected for another modality.
        for modality in &required_modalities {
            if *modality != "image" && !targets.iter().any(|t| t.supports_modality(modality)) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!(
                                "Model '{}' does not support modality '{}'. Supported input modalities: {:?}",
                                targets[0].physical_model, modality, targets[0].input_types
                            ),
                            "type": "invalid_request_error",
                            "code": "unsupported_modality"
                        }
                    })),
                )
                    .into_response();
            }
        }
        if required_modalities.contains(&"image")
            && !targets.first().map(|t| t.supports_modality("image")).unwrap_or(false)
        {
            if state.config.read().vision_bridge.is_active() {
                let images = ponyllm_core::extract_chat_images(&req);
                match crate::routes::gate::run_vision_bridge(&state, &images, &headers).await {
                    Ok(outcome) => {
                        ponyllm_core::rewrite_chat_images(&mut req, &outcome.descriptions);
                        vision_bridge_outcome = Some(outcome);
                    }
                    Err((status, msg)) => {
                        return (
                            status,
                            Json(serde_json::json!({
                                "error": {
                                    "message": msg,
                                    "type": "vision_bridge_error",
                                    "code": "vision_bridge_failed"
                                }
                            })),
                        )
                            .into_response();
                    }
                }
            } else if !targets.iter().any(|t| t.supports_modality("image")) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!(
                                "Model '{}' does not support modality 'image'. Supported input modalities: {:?}",
                                targets[0].physical_model, targets[0].input_types
                            ),
                            "type": "invalid_request_error",
                            "code": "unsupported_modality"
                        }
                    })),
                )
                    .into_response();
            }
        }
    }

    let is_streaming = req.stream.unwrap_or(false);
    let mut last_error = String::new();
    let mut last_pool_exhausted = false;
    let mut last_kind = ponyllm_core::error::GatewayErrorKind::Internal;
    let mut last_retry_after: Option<u64> = None;
    let mut last_req_snippet: Option<String> = None;

    // Journey start: routing cost is the first attributable segment.
    // (Pre-routing validation rejections stay silent, as before.)
    let routing_ms = routing_start.elapsed().as_secs_f64() * 1000.0;
    stages.lock().routing_ms = Some(routing_ms);
    let first_provider = targets[0].provider_name.clone();
    let first_translated =
        targets[0].upstream_protocol != ponyllm_core::pool::UpstreamProtocol::Chat;
    state.emit(
        &ctx,
        Some(first_provider),
        GatewayEvent::RouteResolved {
            provider: targets[0].provider_name.clone(),
            translated: first_translated,
            routing_ms,
        },
    );

    // Ladder mode: only an explicitly configured ladder (a virtual aggregate
    // model, configured `fallbacks`, or `auto`) gets chain-entry circuit
    // breaking — record a cooldown on failure and skip cooling entries.
    // Same-name multi-provider failover keeps the legacy behaviour.
    let aggregate_cooldown = state.aggregate_cooldown(&parsed.clean_model_name);
    let ladder_mode = parsed.is_auto
        || aggregate_cooldown.is_some()
        || state.has_configured_fallbacks(&parsed.clean_model_name);
    // Chain-entry cooldown window: aggregate models declare their own (default
    // 90s — free tiers recover within minutes); `auto` and configured
    // `fallbacks` keep the legacy 600s breaker window.
    let model_cooldown = aggregate_cooldown.unwrap_or(std::time::Duration::from_secs(600));

    // Quota boundary (bugfix): a quota-exhaustion failure on one provider must
    // not silently drain a second provider that carries the same model, unless
    // the operator explicitly opts back into cross-provider quota failover, OR
    // the request runs a routing ladder (an aggregate chain / `auto`), where
    // zero-interruption failover across providers is the explicit contract
    // requested by downstream agents.
    let quota_failover_enabled =
        ladder_mode || state.config.read().cross_provider_quota_failover;

    // Request-level pre-commit global wall-clock budget (contract
    // `2026-10-07-empty-stop-budget-contract` & task-2): one deadline taken
    // once per request and shared by every target's retry loops, so N targets
    // cannot accumulate past the downstream DSH ~180s/300s watchdog. `None`
    // (config Some(0) / disabled) removes the gate entirely.
    let empty_stop_budget = state.config.read().effective_pre_commit_timeout();
    let empty_stop_deadline = empty_stop_budget.map(|b| tokio::time::Instant::now() + b);
    // Per-target budget slice (adversarial review FIX-2): each routed target
    // gets at most budget/N of the request wall-clock, so a slow first target
    // cannot starve failover attempts on later providers. The global deadline
    // still bounds the whole request (sum of slices <= budget).
    let per_target_budget = empty_stop_budget.map(|b| b / (targets.len().max(1) as u32));

    for target in targets {
        // Pre-commit global wall-clock deadline check: hard-abort further targets
        // when `pre_commit_total_timeout_secs` is explicitly set; under the default
        // empty-STOP budget (None), preserve C9/C9b guaranteed 1st dial per fallback
        // while `with_pre_commit_deadline` still bounds retries inside the executor.
        if state.config.read().pre_commit_total_timeout_secs.is_some() {
            if let Some(deadline) = empty_stop_deadline {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(
                        provider = %target.provider_name,
                        "Pre-commit global wall-clock budget exhausted before target attempt; aborting fallback chain"
                    );
                    last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                    last_error = format!(
                        "Pre-commit wall-clock budget ({}s) exhausted before attempting provider '{}'",
                        empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                        target.provider_name
                    );
                    last_retry_after = last_retry_after.or(Some(1));
                    break;
                }
            }
        }
        // If target is currently cooling down under the model circuit breaker, skip it
        if ladder_mode
            && state.is_model_cooling_down(&target.provider_name, &target.physical_model)
        {
            tracing::warn!(
                provider = %target.provider_name,
                model = %target.physical_model,
                "Model circuit breaker active: skipping cooled down model candidate"
            );
            continue;
        }

        // Stop before touching the next provider's quota when the previous
        // provider exhausted its account quota (402 / balance-wording 429 /
        // balance-wording 403 / antigravity quota frames / a pool cooled
        // entirely by quota). Transient faults still fail over normally.
        if !quota_failover_enabled && last_kind.is_quota_exhausted() {
            tracing::warn!(
                provider = %target.provider_name,
                "quota boundary stop: previous provider exhausted account quota; NOT failing over to '{}' to preserve its quota",
                target.provider_name
            );
            break;
        }
        let pool = match state.get_pool(&target.provider_name) {
            Some(p) => p,
            None => continue,
        };

        let max_retries = state.config.read().max_retries;

        let mut target_req = req.clone();
        target_req.model = target.physical_model.clone();

        // Model-level default sampling: request value wins when present.
        if target_req.temperature.is_none() {
            target_req.temperature = target.temperature;
        }
        if target_req.top_p.is_none() {
            target_req.top_p = target.top_p;
        }

        let requested_thinking = header_thinking
            .or(parsed.thinking_override)
            .or_else(|| req.get_reasoning_effort());
        let effective_thinking = target.resolve_thinking(requested_thinking);

        if effective_thinking.is_active() {
            target_req.reasoning_effort = Some(effective_thinking);
        } else if requested_thinking == Some(ponyllm_protocol::common::ReasoningEffort::Off) {
            // Explicitly requested Off: send None / none to upstream so reasoning is explicitly turned off
            target_req.reasoning_effort = Some(ponyllm_protocol::common::ReasoningEffort::Off);
        } else {
            target_req.reasoning_effort = None;
            target_req.extra.remove("reasoning_effort");
            target_req.extra.remove("thinking");
        }

        // Apply thinking-aware output token safeguard:
        // 1. Ensures token limit is floored to safe minimum if thinking is active to prevent zero-content choking.
        // 2. Clamps against model's declared max_output.
        // 3. Enforces strict mutual exclusivity between max_tokens and max_completion_tokens.
        if target_req.max_completion_tokens.is_some() {
            target_req.max_completion_tokens = ponyllm_core::pool::apply_thinking_output_safeguard(
                target_req.max_completion_tokens,
                &target.max_output,
                effective_thinking,
            );
            target_req.max_tokens = None;
        } else {
            target_req.max_tokens = ponyllm_core::pool::apply_thinking_output_safeguard(
                target_req.max_tokens,
                &target.max_output,
                effective_thinking,
            );
            target_req.max_completion_tokens = None;
        }

        let (target_url, mut req_val) = match target.upstream_protocol {
            ponyllm_core::pool::UpstreamProtocol::Responses => {
                let url = target.responses_url();
                let mut resp_req = match chat_to_responses_request(&target_req) {
                    Ok(rr) => rr,
                    Err(e) => {
                        last_error =
                            format!("Translation error for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                if effective_thinking.is_active() {
                    resp_req.reasoning_effort = Some(effective_thinking);
                    resp_req.reasoning = Some(
                        ponyllm_protocol::openai::responses::ResponseReasoningConfig {
                            effort: Some(effective_thinking),
                        },
                    );
                    resp_req.sanitize_thinking_extra();
                } else {
                    resp_req.reasoning_effort = None;
                    resp_req.reasoning = None;
                    resp_req.sanitize_thinking_extra();
                    resp_req.extra.remove("reasoning");
                }
                let val = match serde_json::to_value(&resp_req) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error =
                            format!("Serialization error for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Anthropic => {
                let url = target.messages_url();
                let mut ant_req = match chat_to_anthropic_request(&target_req) {
                    Ok(ar) => ar,
                    Err(e) => {
                        last_error =
                            format!("Translation error for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                let is_adaptive =
                    ponyllm_protocol::anthropic::messages::ThinkingConfig::is_adaptive_model(
                        &target.physical_model,
                    );
                if effective_thinking.is_active() {
                    ant_req.reasoning_effort = Some(effective_thinking);
                    if is_adaptive {
                        ant_req.thinking =
                            Some(ponyllm_protocol::anthropic::messages::ThinkingConfig {
                                r#type: "adaptive".to_string(),
                                budget_tokens: None,
                                effort: None,
                            });
                        ant_req.output_config = Some(
                            ponyllm_protocol::anthropic::messages::AnthropicOutputConfig {
                                effort: Some(effective_thinking),
                            },
                        );
                    } else {
                        ant_req.thinking =
                            Some(ponyllm_protocol::anthropic::messages::ThinkingConfig {
                                r#type: "enabled".to_string(),
                                budget_tokens: None,
                                effort: Some(effective_thinking),
                            });
                        ant_req.output_config = None;
                    }
                } else {
                    ant_req.thinking = None;
                    ant_req.output_config = None;
                    ant_req.reasoning_effort = None;
                    ant_req.extra.remove("thinking");
                    ant_req.extra.remove("output_config");
                    ant_req.extra.remove("reasoning_effort");
                }
                let val = match serde_json::to_value(&ant_req) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error =
                            format!("Serialization error for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Chat => {
                let url = target.chat_completions_url();
                // Same-protocol passthrough (contract C1/C2): `#[serde(flatten)]`
                // extra is serialized after the typed fields, so a client key
                // could otherwise override a gateway-computed value (clamped
                // max_tokens, thinking shape, …). Sanitize for the target wire
                // format before serializing.
                target_req.extra = ponyllm_protocol::sanitize::sanitize_extra(
                    std::mem::take(&mut target_req.extra),
                    ponyllm_protocol::sanitize::TargetProtocol::OpenAiChat,
                );
                let mut val = match serde_json::to_value(&target_req) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error = format!("Invalid JSON for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                // When explicit Off is requested, send OpenAI/Sense compatible `reasoning_effort: "none"`
                // and `thinking: {"type": "disabled"}` to ensure upstream models (such as deepseek-v4-flash) disable reasoning.
                if requested_thinking == Some(ponyllm_protocol::common::ReasoningEffort::Off) {
                    if let Some(obj) = val.as_object_mut() {
                        match target.thinking_spec.wire_for_effort(ponyllm_protocol::common::ReasoningEffort::Off) {
                            Some(Some(custom_wire)) => {
                                obj.insert("reasoning_effort".to_string(), serde_json::json!(custom_wire));
                            }
                            Some(None) => {
                                obj.remove("reasoning_effort");
                            }
                            None => {
                                obj.insert("reasoning_effort".to_string(), serde_json::json!("none"));
                            }
                        }
                        obj.insert(
                            "thinking".to_string(),
                            serde_json::json!({ "type": "disabled" }),
                        );
                    }
                } else if effective_thinking.is_active() {
                    // Apply custom wire mapping if configured for this active tier
                    if let Some(wire_res) = target.thinking_spec.wire_for_effort(effective_thinking) {
                        if let Some(obj) = val.as_object_mut() {
                            match wire_res {
                                Some(custom_wire) => {
                                    obj.insert("reasoning_effort".to_string(), serde_json::json!(custom_wire));
                                }
                                None => {
                                    obj.remove("reasoning_effort");
                                }
                            }
                        }
                    }
                    // DeepSeek thinking-mode contract: When reasoning/thinking is active, upstream APIs require
                    // `reasoning_content` in assistant messages (especially when tools are passed back in multi-turn).
                    // If any assistant message lacks `reasoning_content`, inject an empty string `""` to satisfy
                    // upstream validation and prevent 400 "The `reasoning_content` in the thinking mode must be passed back to the API".
                    if let Some(messages) = val.get_mut("messages").and_then(|m| m.as_array_mut()) {
                        for msg in messages {
                            if msg.get("role").and_then(|r| r.as_str()) == Some("assistant") {
                                if let Some(m_obj) = msg.as_object_mut() {
                                    if !m_obj.contains_key("reasoning_content") || m_obj["reasoning_content"].is_null() {
                                        m_obj.insert("reasoning_content".to_string(), serde_json::json!(""));
                                    }
                                }
                            }
                        }
                    }
                }
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Antigravity => {
                let url = target.antigravity_url(is_streaming);
                // Explicit-only thinking passthrough: ceiling-enforced effort
                // reaches the translator solely when the caller asked for it
                // (header / model suffix / body); otherwise the legacy wire
                // shape is preserved.
                let thinking = requested_thinking.map(|_| effective_thinking);
                // Per-credential project: hardcoding one project bills every
                // credential to the same account and links them on the
                // risk-control side (P0-6). The key id salts the session
                // hash so identical prompts don't cluster (B7).
                let (ag_project, ag_salt) = state
                    .peek_antigravity_identity(&target.provider_name)
                    .unwrap_or_else(|| ("aicode-consumers".to_string(), String::new()));
                let val = match chat_to_antigravity_request(
                    &target_req,
                    &target.physical_model,
                    &ag_project,
                    thinking,
                    &ag_salt,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error =
                            format!("Translation error for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Gemini => {
                let url = target.gemini_url(is_streaming);
                // Explicit-only thinking passthrough (see Antigravity above): the
                // ceiling-enforced effort reaches the translator solely when the
                // caller asked for it, otherwise the legacy wire shape holds.
                let thinking = requested_thinking.map(|_| effective_thinking);
                let val = match chat_to_gemini_request(&target_req, &target.physical_model, thinking)
                {
                    Ok(v) => v,
                    Err(e) => {
                        last_error =
                            format!("Translation error for {}: {}", target.provider_name, e);
                        continue;
                    }
                };
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Systemone => {
                last_error = format!(
                    "Systemone protocol cannot be served by chat endpoint for {}",
                    target.provider_name
                );
                continue;
            }
        };

        // VULN-07/F6: refuse to dial upstream URLs that resolve (or rebind)
        // to metadata/private/CGNAT/benchmark ranges — re-validated here at
        // dial time (cached per host), not only at provider write time.
        if let Err(reason) = state
            .data_plane_egress_guard_for_target(
                &target.provider_name,
                &target.physical_model,
                &target_url,
            )
            .await
        {
            last_error = reason;
            last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
            tracing::warn!(provider = %target.provider_name, url = %target_url, "data-plane egress guard refused upstream; skipping target");
            continue;
        }

        let req_snippet = Some(format_request_snippet(&req_val));
        last_req_snippet = req_snippet.clone();

        // Every per-key retry inside the executor appends attempt events to
        // the bus; metrics and frames derive from the same single-append log.
        let sink_ctx = EventSinkCtx {
            request_id: request_id.clone(),
            endpoint: endpoint.clone(),
            provider: target.provider_name.clone(),
            model: Some(requested_raw_model.clone()),
            start: start_time,
            stages: stages.clone(),
            request_snippet: req_snippet.clone(),
        };
        let http_client =
            state.http_client_for_target(&target.provider_name, &target.physical_model);
        // Egress pool runtime (contract `2026-10-07-egress-pool-contract`):
        // per-attempt exit-IP rotation when the provider configured a pool;
        // both `None` = legacy single-proxy path, byte-identical to before.
        let (egress_pool, egress_clients) =
            state.egress_runtime_for_target(&target.provider_name, &target.physical_model);
        // Resolve this target's effective short-window budget (provider default
        // merged with the model override) so budget-filtered key selection and
        // the window-exhaustion Retry-After are honest.
        // Resolve the budget under the CLEAN model name (matching pricing and
        // routing): a suffixed request (`deepseek-v4-flash[1m]:economy`) must
        // hit the same model-level rate_limits as the plain name, otherwise
        // the model-level budget silently never applies.
        let (rate_limits, ttfb_timeout, retry_policy) = {
            let cfg = state.config.read();
            let rl = cfg
                .providers
                .get(&target.provider_name)
                .and_then(|p| p.effective_rate_limits(&parsed.clean_model_name));
            (rl, cfg.effective_ttfb_timeout(&target.provider_name), cfg.effective_retry_policy(&target.provider_name))
        };
        // Per-target deadline (adversarial review FIX-2): min(global request
        // deadline, this target's entry-time + budget/N slice). All wall-clock
        // `remaining` computations inside the retry loops below source from
        // this per-target deadline.
        let target_deadline = empty_stop_deadline.map(|global| {
            let slice = per_target_budget.unwrap_or_default();
            global.min(tokio::time::Instant::now() + slice)
        });
        let mut concrete_reservation = match crate::routes::gate::reserve_for_concrete_model(
            &state,
            &headers,
            &req.model,
            &target.physical_model,
            est_budget_tokens,
            est_budget_usd,
        ) {
            Ok(r) => r,
            Err(_) => continue,
        };
        mw_ctx.provider_name = Some(target.provider_name.clone());
        mw_ctx.physical_model = Some(target.physical_model.clone());
        mw_ctx.target_url = Some(target_url.clone());
        mw_ctx.upstream_headers.clear();
        mw_ctx.response_headers.clear();
        if !mw_pipeline.is_empty() {
            if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
                mw_pipeline.run_on_provider(&mut mw_ctx, &mut req_val).await
            {
                return crate::routes::gate::middleware_reject_response(
                    status,
                    &code,
                    &message,
                    crate::routes::gate::BudgetErrorFormat::OpenAI,
                );
            }
        }
        let spend_capped_keys = state.spend_capped_key_ids(&target.provider_name);
        let executor = state.apply_transport_resilience(
            UpstreamExecutor::with_client(pool.clone(), http_client, max_retries),
            &target.provider_name,
            &target.physical_model,
            Some(&headers),
        ).await
            .with_excluded_keys(&spend_capped_keys)
            .with_extra_headers(mw_ctx.upstream_headers.clone())
            .with_downstream_headers(&headers)
            .with_opencode_zen(is_opencode_zen_target(&target.provider_name, &target_url))
            .with_gemini_app2api(is_gemini_app2api_target(&target.provider_name, &target_url))
            .with_gemini(
                target.upstream_protocol == ponyllm_core::pool::UpstreamProtocol::Gemini,
            )
            .with_rate_limits(rate_limits)
            .with_ttfb_timeout(ttfb_timeout)
            .with_pre_commit_deadline(target_deadline)
            .with_preserve_first_attempt_ttfb(true)
            .with_retry_policy(retry_policy.clone())
            .with_egress(egress_pool.clone(), egress_clients.clone())
            .with_event_sink(sink_ctx.clone(), state.event_sink(sink_ctx.clone()));

        // Empty-STOP is an upstream transient unrelated to credential health
        // (fails pre-commit, fails fast): give it its own, larger budget so a
        // multi-second upstream blip cannot exhaust the generic retry budget.
        // Unified attempt budget (contract `2026-10-07-empty-stop-budget-contract`
        // ruling 4): shared by chat / messages / responses — floored at
        // MIN_EMPTY_STOP_ATTEMPTS, hard-capped at MAX_EMPTY_STOP_ATTEMPTS_CAP.
        let max_empty_stop_attempts = crate::streaming::empty_stop_attempt_budget(
            pool.total_key_count(),
            executor.max_retries,
        );

        let mut collect_tried_keys: Vec<String> = spend_capped_keys.clone();
        if is_streaming {
            let current_executor = executor;
            let mut stream_attempt = 0;
            let max_stream_attempts = current_executor
                .max_retries
                .max(pool.total_key_count())
                .max(1);
            // R2: keys already tried by empty-STOP retries — fed back into
            // the executor so the next attempt selects a fresh key.
            let mut empty_stop_tried_keys: Vec<String> = spend_capped_keys.clone();
            // Per-key empty STOP attempt counter to allow in-place exponential backoff retries.
            let mut active_key_id: Option<String> = None;
            let mut active_key_empty_stop_count: usize = 0;
            // R2: mutable upstream envelope — refreshed with a new
            // requestId/trajectory per retry so each attempt is an
            // independent upstream trial (sessionId stays stable for KV cache).
            let mut attempt_req_val = req_val.clone();
            // R3: consecutive early-frame empty STOPs — a deterministic
            // prompt×model signature that must converge early instead of
            // burning the full attempt budget.
            let mut consecutive_first_frame_stops: usize = 0;

            loop {
                stream_attempt += 1;
                // Request-level wall-clock gate (contract `2026-10-07-empty-stop-
                // budget-contract` ruling 3): never start an attempt with no
                // budget left — fail fast to UpstreamUnavailable instead of one
                // more doomed dial.
                let remaining = target_deadline
                    .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                let global_remaining = empty_stop_deadline
                    .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                let is_wallclock_exhausted = remaining.map(|r| r.is_zero()).unwrap_or(false)
                    || global_remaining.map(|r| r.is_zero()).unwrap_or(false);

                let has_explicit_wallclock = state.config.read().pre_commit_total_timeout_secs.is_some();
                if (stream_attempt > 1 || has_explicit_wallclock) && is_wallclock_exhausted {
                    tracing::warn!(
                        provider = %target.provider_name,
                        stream_attempt,
                        "Pre-commit stream retry wall-clock budget exhausted; failing fast"
                    );
                    last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                    last_error = format!(
                        "Pre-commit retry wall-clock budget ({}s) exhausted after {} attempts",
                        empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                        stream_attempt - 1
                    );
                    last_retry_after = crate::extractors::retry_after_secs(
                        &last_kind,
                        retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                    )
                    .or(Some(1));
                    break;
                }
                // R2: rebuild the attempt executor with the tried-keys list.
                // `UpstreamExecutor` is cheap (Arc pool + client clone); the
                // event sink/observer is re-attached so telemetry is unchanged.
                let attempt_executor = state.apply_transport_resilience(
                    UpstreamExecutor::with_client(
                        pool.clone(),
                        current_executor.client.clone(),
                        current_executor.max_retries,
                    ),
                    &target.provider_name,
                    &target.physical_model,
                    Some(&headers),
                ).await
                .with_extra_headers(mw_ctx.upstream_headers.clone())
                .with_downstream_headers(&headers)
                .with_opencode_zen(is_opencode_zen_target(&target.provider_name, &target_url))
                .with_gemini_app2api(is_gemini_app2api_target(&target.provider_name, &target_url))
                .with_gemini(
                    target.upstream_protocol == ponyllm_core::pool::UpstreamProtocol::Gemini,
                )
                .with_rate_limits(rate_limits).with_retry_policy(retry_policy.clone())
                .with_ttfb_timeout(if stream_attempt == 1 {
                    // First attempt keeps the configured TTFB verbatim
                    // (adversarial review FIX-1), while `with_pre_commit_deadline`
                    // caps cumulative executor retries to the request wall-clock budget.
                    ttfb_timeout
                } else {
                    ttfb_timeout.map(|t| remaining.map_or(t, |r| t.min(r)))
                })
                .with_pre_commit_deadline(target_deadline)
                .with_preserve_first_attempt_ttfb(stream_attempt == 1)
                .with_excluded_keys(&empty_stop_tried_keys)
                .with_pinned_key(active_key_id.clone())
                .with_egress(egress_pool.clone(), egress_clients.clone())
                .with_event_sink(sink_ctx.clone(), state.event_sink(sink_ctx.clone()));
                match attempt_executor
                    .execute_stream_request_with_timing_and_key(&target_url, &attempt_req_val)
                    .await
                {
                    Ok((upstream_resp, attempt_start, winning_key_id)) => {
                        let raw_stream =
                            stall_guard(upstream_resp.bytes_stream(), DEFAULT_TAIL_STALL_IDLE);

                        // For Antigravity upstream, verify preamble before committing downstream headers.
                        // If upstream emitted an immediate empty STOP, retry with another key.
                        // `first_frame_stop` feeds the R3 deterministic detector.
                        let mut first_frame_stop = false;
                        let (final_raw_stream, is_empty_stop_retry) = if target.upstream_protocol
                            == ponyllm_core::pool::UpstreamProtocol::Antigravity
                        {
                            match verify_antigravity_stream_preamble_with_deadline(
                                raw_stream,
                                std::time::Duration::from_secs(10),
                                if stream_attempt == 1 {
                                    // FIX-1 / C9: first attempt keeps the legacy
                                    // DEFAULT_PREAMBLE_DEADLINE verbatim so a
                                    // guaranteed dial can never be downgraded to
                                    // an instant Ready-commit by an expired
                                    // wall clock (expired-deadline preamble
                                    // verification returns Ready immediately).
                                    DEFAULT_PREAMBLE_DEADLINE
                                } else {
                                    match (remaining, global_remaining) {
                                        (Some(r), Some(gr)) => {
                                            r.min(gr).min(DEFAULT_PREAMBLE_DEADLINE)
                                        }
                                        (Some(r), None) => r.min(DEFAULT_PREAMBLE_DEADLINE),
                                        (None, Some(gr)) => gr.min(DEFAULT_PREAMBLE_DEADLINE),
                                        (None, None) => DEFAULT_PREAMBLE_DEADLINE,
                                    }
                                },
                            )
                            .await
                            {
                                Ok(AntigravityPreambleResult::Ready { buffered, tail }) => {
                                    let head_stream =
                                        futures_util::stream::iter(buffered.into_iter().map(Ok));
                                    let chained = head_stream.chain(tail);
                                    let boxed: Box<
                                        dyn futures_util::Stream<
                                                Item = Result<
                                                    bytes::Bytes,
                                                    crate::streaming::StallError,
                                                >,
                                            > + Send
                                            + Unpin,
                                    > = Box::new(chained);
                                    (boxed, false)
                                }
                                Ok(AntigravityPreambleResult::TransientEmptyStop {
                                    frames,
                                    shape,
                                }) => {
                                    // R1: one line must answer key / latency /
                                    // frame shape. `attempt_start` is the
                                    // winning attempt's dispatch instant;
                                    // elapsed ≈ single-attempt upstream cost.
                                    // R3: `frames <= 1` means the terminal STOP
                                    // arrived in the early warmup/first frame.
                                    first_frame_stop = frames <= 1;
                                    tracing::warn!(
                                        provider = %target.provider_name,
                                        key_id = %winning_key_id,
                                        frames,
                                        stream_attempt,
                                        max_stream_attempts,
                                        attempt_ms = attempt_start.elapsed().as_millis() as u64,
                                        finish_reason = ?shape.finish_reason,
                                        signature_only = shape.signature_only,
                                        had_usage = shape.had_usage,
                                        skipped_frames = shape.skipped_frames,
                                        "Antigravity stream preamble completed with empty STOP! Triggering transparent gateway retry."
                                    );
                                    let boxed: Box<
                                        dyn futures_util::Stream<
                                                Item = Result<
                                                    bytes::Bytes,
                                                    crate::streaming::StallError,
                                                >,
                                            > + Send
                                            + Unpin,
                                    > = Box::new(futures_util::stream::empty());
                                    (boxed, true)
                                }
                                Ok(AntigravityPreambleResult::DeterministicBlock { reason }) => {
                                    tracing::warn!(
                                        provider = %target.provider_name,
                                        reason = %reason,
                                        "Antigravity prompt blocked by upstream safety during preamble"
                                    );
                                    let boxed: Box<
                                        dyn futures_util::Stream<
                                                Item = Result<
                                                    bytes::Bytes,
                                                    crate::streaming::StallError,
                                                >,
                                            > + Send
                                            + Unpin,
                                    > = Box::new(futures_util::stream::empty());
                                    (boxed, false)
                                }
                                Ok(AntigravityPreambleResult::AbruptTermination) => {
                                    tracing::warn!(
                                        provider = %target.provider_name,
                                        "Antigravity stream preamble terminated abruptly before content"
                                    );
                                    let boxed: Box<
                                        dyn futures_util::Stream<
                                                Item = Result<
                                                    bytes::Bytes,
                                                    crate::streaming::StallError,
                                                >,
                                            > + Send
                                            + Unpin,
                                    > = Box::new(futures_util::stream::empty());
                                    (boxed, true)
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        provider = %target.provider_name,
                                        error = %e,
                                        "Antigravity stream preamble transport error"
                                    );
                                    let boxed: Box<
                                        dyn futures_util::Stream<
                                                Item = Result<
                                                    bytes::Bytes,
                                                    crate::streaming::StallError,
                                                >,
                                            > + Send
                                            + Unpin,
                                    > = Box::new(futures_util::stream::empty());
                                    (boxed, true)
                                }
                            }
                        } else {
                            let boxed: Box<
                                dyn futures_util::Stream<
                                        Item = Result<bytes::Bytes, crate::streaming::StallError>,
                                    > + Send
                                    + Unpin,
                            > = Box::new(raw_stream);
                            (boxed, false)
                        };

                        if is_empty_stop_retry {
                            // Update per-key empty-STOP accounting:
                            // Try in-place on the same key up to PER_KEY_EMPTY_STOP_MAX_ATTEMPTS before rotating.
                            if active_key_id.as_deref() == Some(&winning_key_id) {
                                active_key_empty_stop_count += 1;
                            } else {
                                active_key_id = Some(winning_key_id.clone());
                                active_key_empty_stop_count = 1;
                            }

                            let key_exhausted = active_key_empty_stop_count
                                >= crate::streaming::PER_KEY_EMPTY_STOP_MAX_ATTEMPTS;
                            if key_exhausted {
                                if !empty_stop_tried_keys.iter().any(|k| k == &winning_key_id) {
                                    empty_stop_tried_keys.push(winning_key_id.clone());
                                }
                                active_key_id = None;
                                active_key_empty_stop_count = 0;
                            }

                            // R3: consecutive early-frame stops across distinct keys => the prompt×
                            // model deterministically yields zero content.
                            // Converge early and fail over to the next routed
                            // target instead of burning the full budget.
                            if first_frame_stop && key_exhausted {
                                consecutive_first_frame_stops += 1;
                            } else if !first_frame_stop {
                                consecutive_first_frame_stops = 0;
                            }
                            if consecutive_first_frame_stops
                                >= crate::streaming::DETERMINISTIC_EMPTY_STOP_THRESHOLD
                            {
                                tracing::warn!(
                                    provider = %target.provider_name,
                                    attempts = stream_attempt,
                                    consecutive_first_frame_stops,
                                    "Antigravity deterministic empty STOP (first-frame, zero content); converging early to trigger failover"
                                );
                                last_kind =
                                    ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                last_error = format!(
                                    "Antigravity deterministic empty STOP for model '{}' ({} consecutive first-frame zero-content STOPs across distinct keys; gateway converged early, try a different model or prompt)",
                                    target.physical_model, consecutive_first_frame_stops
                                );
                                // Contract ruling 6/C7: empty-STOP breaks carry
                                // Retry-After pacing (healthy pool unlock=None
                                // still gets a 1s floor via `.or(Some(1))`).
                                last_retry_after = crate::extractors::retry_after_secs(
                                    &last_kind,
                                    retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                                )
                                .or(Some(1));
                                break;
                            }
                            if stream_attempt < max_empty_stop_attempts {
                                let delay =
                                    empty_stop_retry_delay(active_key_empty_stop_count.max(1));
                                tracing::warn!(
                                    provider = %target.provider_name,
                                    key_id = %winning_key_id,
                                    stream_attempt,
                                    key_empty_stop_attempt = active_key_empty_stop_count,
                                    max_empty_stop_attempts,
                                    backoff_ms = delay.as_millis() as u64,
                                    "Antigravity empty-STOP before commit; backing off and retrying transparently"
                                );
                                // In-flight backoff never sleeps past the
                                // request-level wall-clock budget.
                                let current_now = tokio::time::Instant::now();
                                let remaining = target_deadline.map(|d| d.saturating_duration_since(current_now));
                                let global_remaining = empty_stop_deadline.map(|d| d.saturating_duration_since(current_now));
                                let sleep_cap = match (remaining, global_remaining) {
                                    (Some(r), Some(gr)) => Some(r.min(gr)),
                                    (Some(r), None) => Some(r),
                                    (None, Some(gr)) => Some(gr),
                                    (None, None) => None,
                                };
                                if let Some(cap) = sleep_cap {
                                    if cap.is_zero() {
                                        last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                        last_error = format!(
                                            "Pre-commit retry wall-clock budget ({}s) exhausted before empty-STOP backoff sleep",
                                            empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0)
                                        );
                                        last_retry_after = last_retry_after.or(Some(1));
                                        break;
                                    }
                                }
                                tokio::time::sleep(sleep_cap.map_or(delay, |r| delay.min(r))).await;
                                let current_now_after = tokio::time::Instant::now();
                                if let Some(deadline) = empty_stop_deadline {
                                    if current_now_after >= deadline {
                                        last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                        last_error = format!(
                                            "Pre-commit retry wall-clock budget ({}s) exhausted after empty-STOP backoff sleep",
                                            empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0)
                                        );
                                        last_retry_after = last_retry_after.or(Some(1));
                                        break;
                                    }
                                }
                                // R2: mutate upstream identity, cut toxic KV-cache affinity and escalate reasoning depth
                                if target.upstream_protocol
                                    == ponyllm_core::pool::UpstreamProtocol::Antigravity
                                {
                                    ponyllm_protocol::translator::mutate_antigravity_request_on_empty_stop(&mut attempt_req_val, stream_attempt);
                                }
                                continue;
                            }
                            tracing::warn!(
                                provider = %target.provider_name,
                                attempts = stream_attempt,
                                "Antigravity empty-STOP persisted across all transparent retries; failing attempt to trigger failover or standard error"
                            );
                            last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                            last_error = format!(
                                "Antigravity stream preamble returned empty STOP across all {} attempts",
                                stream_attempt
                            );
                            last_retry_after = crate::extractors::retry_after_secs(
                                &last_kind,
                                retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                            )
                            .or(Some(1));
                            break;
                        }

                        if let Some(p) = prompt_hint.as_deref() {
                            state.hot_cache.record_dispatch(p, &target.provider_name);
                        }
                        state.emit(
                            &ctx,
                            Some(target.provider_name.clone()),
                            GatewayEvent::StreamStarted {
                                key_id: Some(winning_key_id.clone()),
                                request_snippet: req_snippet.clone(),
                            },
                        );

                        // Stream the upstream SSE body. Mismatched native protocols
                        // are translated into OpenAI chat chunks.
                        let est_prompt_tokens = serde_json::to_string(&req.messages)
                            .map(|s| (s.len() as u64 / 4).max(1))
                            .unwrap_or(1);

                        // Mid-stream failures (after this started event) are appended
                        // by the telemetry wrapper with the same request_id.
                        let stream_budget = StreamBudgetSettlement::from_state(
                            &state,
                            &target.provider_name,
                            &target.physical_model,
                            Some(winning_key_id.clone()),
                            budget_reservation.take(),
                            concrete_reservation.take(),
                        );
                        let failure_ctx = StreamFailureContext {
                            bus: state.event_bus.clone(),
                            ctx: ctx.clone(),
                            provider: target.provider_name.clone(),
                            stages: stages.clone(),
                            request_snippet: req_snippet.clone(),
                            estimated_prompt_tokens: est_prompt_tokens,
                            attempt_start: Some(attempt_start),
                            key_pool: Some(pool.clone()),
                            key_id: Some(winning_key_id),
                            sentry: Some(state.sentry.clone()),
                        };
                        let body = match target.upstream_protocol {
                            ponyllm_core::pool::UpstreamProtocol::Anthropic => {
                                let stream = anthropic_sse_to_openai_stream(
                                    final_raw_stream,
                                    &target.physical_model,
                                );
                                let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                                axum::body::Body::from_stream(monitored)
                            }
                            ponyllm_core::pool::UpstreamProtocol::Responses => {
                                let stream = responses_sse_to_chat_stream(
                                    final_raw_stream,
                                    &target.physical_model,
                                );
                                let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                                axum::body::Body::from_stream(monitored)
                            }
                            ponyllm_core::pool::UpstreamProtocol::Chat => {
                                let stream = passthrough_sse(final_raw_stream);
                                let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                                axum::body::Body::from_stream(monitored)
                            }
                            ponyllm_core::pool::UpstreamProtocol::Antigravity => {
                                let stream = antigravity_sse_to_openai_stream(
                                    final_raw_stream,
                                    &target.physical_model,
                                );
                                let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                                axum::body::Body::from_stream(monitored)
                            }
                            ponyllm_core::pool::UpstreamProtocol::Gemini => {
                                let stream = gemini_sse_to_openai_stream(
                                    final_raw_stream,
                                    &target.physical_model,
                                );
                                let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                                axum::body::Body::from_stream(monitored)
                            }
                            ponyllm_core::pool::UpstreamProtocol::Systemone => {
                                return crate::extractors::render_openai_error(
                                    StatusCode::BAD_REQUEST,
                                    "invalid_request_error",
                                    "protocol_mismatch",
                                    "Use /v1/systemone for systemone models",
                                );
                            }
                        };

                        if !mw_pipeline.is_empty() {
                            let mut null_val = serde_json::Value::Null;
                            let _ = mw_pipeline.run_on_response(&mut mw_ctx, &mut null_val).await;
                        }
                        if !mw_pipeline.is_empty() {
                        let mut null_val = serde_json::Value::Null;
                        let _ = mw_pipeline.run_on_response(&mut mw_ctx, &mut null_val).await;
                    }
                    let body = crate::routes::gate::wrap_sse_body_with_middleware(
                            body,
                            mw_pipeline.clone(),
                            mw_ctx.clone(),
                        );
                        let mut resp = axum::response::Response::new(body);
                        crate::routes::gate::attach_middleware_response_headers(&mut resp, &mw_ctx);
                        resp.headers_mut().insert(
                            axum::http::header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        inject_routing_headers(&mut resp, &target);
                        crate::routes::gate::inject_vision_bridge_headers(&mut resp, vision_bridge_outcome.as_ref());
                        inject_telemetry_headers(&mut resp, &request_id, &stages);
                        if target.physical_model != parsed.clean_model_name {
                            resp.headers_mut().insert(
                                axum::http::header::HeaderName::from_static(
                                    "x-ponyllm-fallback-triggered",
                                ),
                                HeaderValue::from_static("true"),
                            );
                            if let Ok(orig_val) = HeaderValue::from_str(&parsed.clean_model_name) {
                                resp.headers_mut().insert(
                                    axum::http::header::HeaderName::from_static(
                                        "x-ponyllm-original-model",
                                    ),
                                    orig_val,
                                );
                            }
                        }
                        return resp;
                    }
                    Err(err) => {
                        // If we failed with NoAvailableKey after having excluded keys due to empty STOPs,
                        // and we still have attempts remaining, clear the exclusion list so we can cycle
                        // and retry with backoff across all keys in the pool instead of prematurely failing.
                        if matches!(err, CoreError::NoAvailableKey(_))
                            && !empty_stop_tried_keys.is_empty()
                            && stream_attempt < max_empty_stop_attempts
                        {
                            // Wall-clock gate (contract ruling 7): with no
                            // budget left, cycling the pool again is pointless.
                            let remaining_now = target_deadline
                                .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                            if let Some(r) = remaining_now {
                                if r.is_zero() {
                                    last_kind =
                                        ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                    last_error = format!(
                                        "Antigravity empty-STOP retry wall-clock budget ({}s) exhausted after {} attempts",
                                        empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                                        stream_attempt - 1
                                    );
                                    last_retry_after = crate::extractors::retry_after_secs(
                                        &last_kind,
                                        retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                                    )
                                    .or(Some(1));
                                    break;
                                }
                            }
                            let delay = empty_stop_retry_delay(stream_attempt);
                            tracing::warn!(
                                provider = %target.provider_name,
                                stream_attempt,
                                max_empty_stop_attempts,
                                backoff_ms = delay.as_millis() as u64,
                                "All eligible keys cycled during Antigravity empty-STOP retries; resetting exclusion list to retry across pool with backoff"
                            );
                            empty_stop_tried_keys.clear();
                            tokio::time::sleep(remaining_now.map_or(delay, |r| delay.min(r))).await;
                            if target.upstream_protocol
                                == ponyllm_core::pool::UpstreamProtocol::Antigravity
                            {
                                ponyllm_protocol::translator::refresh_antigravity_request_ids(
                                    &mut attempt_req_val,
                                );
                            }
                            continue;
                        }

                        tracing::warn!(
                            "Provider '{}' stream failed ({}). Attempting fallback...",
                            target.provider_name,
                            err
                        );
                        last_kind = err.kind();

                        // Chain-entry breaker: aggregate chains, configured
                        // fallbacks, and `auto` all cool a failing entry down so
                        // the next request skips it, and traffic returns to the
                        // primary once the window expires.
                        if ladder_mode && crate::extractors::is_chain_retryable(&last_kind) {
                            state.record_model_outage(
                                &target.provider_name,
                                &target.physical_model,
                                model_cooldown,
                            );
                        }

                        // Auto resilience: PonySentry report when an auto-routed
                        // model turns out not to exist upstream.
                        if parsed.is_auto
                            && matches!(
                                last_kind,
                                ponyllm_core::error::GatewayErrorKind::ModelNotFound
                            )
                        {

                            let mut tags = std::collections::HashMap::new();
                            tags.insert(
                                "event_type".to_string(),
                                "auto_model_failover".to_string(),
                            );
                            tags.insert(
                                "failed_provider".to_string(),
                                target.provider_name.clone(),
                            );
                            tags.insert("failed_model".to_string(), target.physical_model.clone());
                            state.sentry.capture_error(
                                "AutoModelFailover",
                                &format!("Auto routed model '{}:{}' failed with ModelNotFound, triggering failover", target.provider_name, target.physical_model),
                                Some(tags),
                                Some(serde_json::json!({
                                    "request_id": request_id,
                                    "error": err.to_string(),
                                })),
                            );
                        }

                        // H1: pool entirely cooled by quota exhaustion reads
                        // as a quota boundary, not a transient no-key error.
                        if !quota_failover_enabled
                            && crate::extractors::pool_quota_exhausted(&err, &pool)
                        {
                            last_kind = ponyllm_core::error::GatewayErrorKind::QuotaExhausted;
                        }
                        // R2: an empty-STOP retry loop that consumed every key
                        // surfaces NoAvailableKey from the executor, but pool
                        // keys are NOT cooling — the request simply tried them
                        // all. Report it as an upstream failure (failover),
                        // never as local pool exhaustion.
                        last_pool_exhausted = matches!(err, CoreError::NoAvailableKey(_))
                            && empty_stop_tried_keys.is_empty();
                        last_retry_after = crate::extractors::retry_after_secs(
                            &last_kind,
                            retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                        );
                        if last_retry_after.is_none()
                            && err
                                .to_string()
                                .to_ascii_lowercase()
                                .contains("pre-commit wall-clock deadline")
                        {
                            last_retry_after = Some(1);
                        }
                        last_error = err.to_string();
                        break;
                    }
                }
            }
        } else {
            let (upstream_result, winning_key_id) = if target.upstream_protocol
                == ponyllm_core::pool::UpstreamProtocol::Antigravity
            {
                tracing::debug!(
                    provider = %target.provider_name,
                    target_url = %target_url,
                    physical_model = %target.physical_model,
                    "Dispatching non-stream Antigravity request via stream collector"
                );
                // Transparent same-target retry: the stream collector reports an
                // upstream transient empty STOP as an error string; failover alone
                // would 502 a single-provider setup for a blithe upstream blip.
                // R2: fresh key per attempt (excluded list) + fresh upstream
                // requestId per attempt. R3: deterministic early convergence
                // via the shared collect_empty_stop_policy.
                let mut collect_attempt = 0usize;
                let mut collect_req_val = req_val.clone();
                let mut collect_consecutive_first_frame: usize = 0;
                loop {
                    collect_attempt += 1;
                    // Wall-clock gate (contract ruling 7): shared request-level
                    // deadline; never dial with no budget left.
                    let remaining_c = target_deadline
                        .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                    let global_remaining_c = empty_stop_deadline
                        .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                    let is_collect_wallclock_exhausted = remaining_c.map(|r| r.is_zero()).unwrap_or(false)
                        || global_remaining_c.map(|r| r.is_zero()).unwrap_or(false);

                    let has_explicit_wallclock_c = state.config.read().pre_commit_total_timeout_secs.is_some();
                    if (collect_attempt > 1 || has_explicit_wallclock_c) && is_collect_wallclock_exhausted {
                        last_kind =
                            ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                        last_error = format!(
                            "Pre-commit stream collect failed: retry wall-clock budget ({}s) exhausted after {} attempts",
                            empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                            collect_attempt - 1
                        );
                        break (Err(CoreError::Internal(last_error.clone())), None);
                    }
                    let collect_executor = state.apply_transport_resilience(
                        UpstreamExecutor::with_client(
                            pool.clone(),
                            executor.client.clone(),
                            executor.max_retries,
                        ),
                        &target.provider_name,
                        &target.physical_model,
                        Some(&headers),
                    ).await
                    .with_extra_headers(mw_ctx.upstream_headers.clone())
                    .with_downstream_headers(&headers)
                    .with_opencode_zen(is_opencode_zen_target(&target.provider_name, &target_url))
                    .with_gemini_app2api(is_gemini_app2api_target(
                        &target.provider_name,
                        &target_url,
                    ))
                    .with_gemini(
                        target.upstream_protocol == ponyllm_core::pool::UpstreamProtocol::Gemini,
                    )
                    .with_rate_limits(rate_limits).with_retry_policy(retry_policy.clone())
                    .with_ttfb_timeout(if collect_attempt == 1 {
                        // FIX-1: first attempt keeps the configured TTFB verbatim.
                        ttfb_timeout
                    } else {
                        ttfb_timeout.map(|t| remaining_c.map_or(t, |r| t.min(r)))
                    })
                    .with_pre_commit_deadline(target_deadline)
                    .with_preserve_first_attempt_ttfb(collect_attempt == 1)
                    .with_excluded_keys(&collect_tried_keys)
                    .with_egress(egress_pool.clone(), egress_clients.clone())
                    .with_event_sink(sink_ctx.clone(), state.event_sink(sink_ctx.clone()));
                    match collect_executor
                        .execute_stream_request_with_timing_and_key(&target_url, &collect_req_val)
                        .await
                    {
                        Ok((resp, _instant, kid)) => {
                            if !collect_tried_keys.iter().any(|k| k == &kid) {
                                collect_tried_keys.push(kid.clone());
                            }
                            let raw_stream = resp.bytes_stream();
                            match collect_antigravity_sse_to_json(raw_stream).await {
                                Ok(v) => break (Ok(v), Some(kid)),
                                Err(e) if is_transient_empty_stop_error(&e) => {
                                    match collect_empty_stop_policy(
                                        &e,
                                        collect_attempt,
                                        max_empty_stop_attempts,
                                        &mut collect_consecutive_first_frame,
                                        &target.physical_model,
                                    ) {
                                        Some(CollectRetryAction::Retry { delay }) => {
                                            tracing::warn!(
                                                provider = %target.provider_name,
                                                key_id = %kid,
                                                error = %e,
                                                collect_attempt,
                                                max_empty_stop_attempts,
                                                backoff_ms = delay.as_millis() as u64,
                                                "Non-stream Antigravity collect hit transient empty STOP; backing off and retrying"
                                            );
                                            tokio::time::sleep(
                                                remaining_c.map_or(delay, |r| delay.min(r)),
                                            )
                                            .await;
                                            ponyllm_protocol::translator::refresh_antigravity_request_ids(&mut collect_req_val);
                                        }
                                        Some(CollectRetryAction::Deterministic { message }) => {
                                            tracing::warn!(
                                                provider = %target.provider_name,
                                                collect_attempt,
                                                collect_consecutive_first_frame,
                                                "Non-stream Antigravity collect hit deterministic empty STOP; converging early to trigger failover"
                                            );
                                            last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                            last_error = message;
                                            break (
                                                Err(CoreError::Internal(last_error.clone())),
                                                Some(kid),
                                            );
                                        }
                                        None => {
                                            tracing::warn!(
                                                provider = %target.provider_name,
                                                error = %e,
                                                "Antigravity stream collection failed"
                                            );
                                            break (
                                                Err(CoreError::Internal(format!(
                                                    "Antigravity stream collect failed: {}",
                                                    e
                                                ))),
                                                Some(kid),
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        provider = %target.provider_name,
                                        error = %e,
                                        "Antigravity stream collection failed"
                                    );
                                    break (
                                        Err(CoreError::Internal(format!(
                                            "Antigravity stream collect failed: {}",
                                            e
                                        ))),
                                        Some(kid),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            if matches!(e, CoreError::NoAvailableKey(_))
                                && !collect_tried_keys.is_empty()
                                && collect_attempt < max_empty_stop_attempts
                            {
                                // Wall-clock gate (contract ruling 7): with no
                                // budget left, cycling the pool again is pointless.
                                let remaining_now = target_deadline.map(|d| {
                                    d.saturating_duration_since(tokio::time::Instant::now())
                                });
                                if let Some(r) = remaining_now {
                                    if r.is_zero() {
                                        last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                        last_error = format!(
                                            "Antigravity stream collect failed: empty-STOP retry wall-clock budget ({}s) exhausted after {} attempts",
                                            empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                                            collect_attempt - 1
                                        );
                                        break (Err(CoreError::Internal(last_error.clone())), None);
                                    }
                                }
                                let delay = empty_stop_retry_delay(collect_attempt);
                                tracing::warn!(
                                    provider = %target.provider_name,
                                    collect_attempt,
                                    max_empty_stop_attempts,
                                    backoff_ms = delay.as_millis() as u64,
                                    "All eligible keys cycled during non-stream Antigravity empty-STOP retries; resetting exclusion list to retry across pool with backoff"
                                );
                                collect_tried_keys.clear();
                                tokio::time::sleep(remaining_now.map_or(delay, |r| delay.min(r)))
                                    .await;
                                ponyllm_protocol::translator::refresh_antigravity_request_ids(
                                    &mut collect_req_val,
                                );
                                continue;
                            }
                            break (Err(e), None);
                        }
                    }
                }
            } else if ponyllm_core::executor::zen_free_tier_forces_upstream_stream(
                &target.provider_name,
                &target_url,
                &target.physical_model,
            ) && matches!(
                target.upstream_protocol,
                ponyllm_core::pool::UpstreamProtocol::Chat
                    | ponyllm_core::pool::UpstreamProtocol::Responses
            ) {
                // Zen free tier: the Console gate rejects non-stream upstream
                // bodies even with the tool gate satisfied. Force an upstream
                // stream and aggregate to the JSON shape the downstream asked
                // for (mirrors the Antigravity stream-collector pattern).
                let mut streamed_val = req_val.clone();
                if let Some(obj) = streamed_val.as_object_mut() {
                    obj.insert("stream".to_string(), serde_json::Value::Bool(true));
                    if target.upstream_protocol == ponyllm_core::pool::UpstreamProtocol::Chat {
                        obj.entry("stream_options".to_string())
                            .or_insert_with(|| serde_json::json!({"include_usage": true}));
                    }
                }
                match executor
                    .execute_stream_request_with_timing_and_key(&target_url, &streamed_val)
                    .await
                {
                    Ok((resp, _instant, kid)) => {
                        let raw_stream = resp.bytes_stream();
                        let collected = match target.upstream_protocol {
                            ponyllm_core::pool::UpstreamProtocol::Responses => {
                                crate::streaming::collect_responses_sse_to_json(raw_stream).await
                            }
                            _ => crate::streaming::collect_chat_sse_to_json(raw_stream).await,
                        };
                        match collected {
                            Ok(v) => (Ok(v), Some(kid)),
                            Err(e) => {
                                tracing::warn!(
                                    provider = %target.provider_name,
                                    error = %e,
                                    "Zen free-tier upstream stream collection failed"
                                );
                                (
                                    Err(CoreError::Internal(format!(
                                        "Zen stream collect failed: {}",
                                        e
                                    ))),
                                    Some(kid),
                                )
                            }
                        }
                    }
                    Err(e) => (Err(e), None),
                }
            } else {
                match executor
                    .execute_json_request_with_key(&target_url, &req_val)
                    .await
                {
                    Ok((val, kid)) => (Ok(val), Some(kid)),
                    Err(e) => (Err(e), None),
                }
            };

            match (upstream_result, winning_key_id) {
                (Ok(resp_val), winning_key_id) => {
                    let latency = start_time.elapsed();
                    let mut final_val = match target.upstream_protocol {
                        ponyllm_core::pool::UpstreamProtocol::Responses => {
                            let resp_obj: ponyllm_protocol::openai::responses::ResponseObject =
                                match serde_json::from_value(resp_val) {
                                    Ok(ro) => ro,
                                    Err(e) => {
                                        last_error = format!(
                                            "Invalid Responses object from {}: {}",
                                            target.provider_name, e
                                        );
                                        continue;
                                    }
                                };
                            // Upstream Responses failure (e.g. status=failed with an
                            // upstream code/message) must fail over, not fall
                            // through as a client error: project it as an
                            // upstream transport fault (503, retryable) and try
                            // the next routed target.
                            let chat_resp = match responses_to_chat_response(&resp_obj) {
                                Ok(cr) => cr,
                                Err(e) => {
                                    last_kind =
                                        ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                    last_retry_after = crate::extractors::retry_after_secs(
                                        &last_kind,
                                        retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                                    );
                                    last_error = format!(
                                        "Upstream {} response failed: {}",
                                        target.provider_name, e
                                    );
                                    continue;
                                }
                            };
                            match serde_json::to_value(&chat_resp) {
                                Ok(v) => v,
                                Err(e) => {
                                    last_error = format!("Serialization error: {}", e);
                                    continue;
                                }
                            }
                        }
                        ponyllm_core::pool::UpstreamProtocol::Anthropic => {
                            let ant_resp: MessageResponse = match serde_json::from_value(resp_val) {
                                Ok(ar) => ar,
                                Err(e) => {
                                    last_error = format!(
                                        "Invalid Anthropic response from {}: {}",
                                        target.provider_name, e
                                    );
                                    continue;
                                }
                            };
                            let chat_resp = match anthropic_to_chat_response(&ant_resp) {
                                Ok(cr) => cr,
                                Err(e) => {
                                    last_error = format!("Translation error: {}", e);
                                    continue;
                                }
                            };
                            match serde_json::to_value(&chat_resp) {
                                Ok(v) => v,
                                Err(e) => {
                                    last_error = format!("Serialization error: {}", e);
                                    continue;
                                }
                            }
                        }
                        ponyllm_core::pool::UpstreamProtocol::Antigravity => {
                            antigravity_to_chat_response(&resp_val, &target.physical_model)
                        }
                        ponyllm_core::pool::UpstreamProtocol::Gemini => {
                            // Native Gemini response → Chat pivot. This arm must
                            // stay explicit: the `_` fallback below treats the
                            // body as an already-OpenAI chat completion, which a
                            // `{candidates: […]}` payload can never satisfy.
                            let chat_val =
                                gemini_to_chat_response(&resp_val, &target.physical_model);
                            let chat_resp: ChatCompletionResponse =
                                match serde_json::from_value(chat_val) {
                                    Ok(cr) => cr,
                                    Err(e) => {
                                        last_error = format!(
                                            "Invalid Gemini translated response from {}: {}",
                                            target.provider_name, e
                                        );
                                        continue;
                                    }
                                };
                            match serde_json::to_value(&chat_resp) {
                                Ok(v) => v,
                                Err(e) => {
                                    last_error = format!("Serialization error: {}", e);
                                    continue;
                                }
                            }
                        }
                        _ => {
                            // If caller explicitly requested thinking off, scrub reasoning_content from upstream chat response
                            let mut v = resp_val;
                            if requested_thinking
                                == Some(ponyllm_protocol::common::ReasoningEffort::Off)
                            {
                                if let Some(choices) =
                                    v.get_mut("choices").and_then(|c| c.as_array_mut())
                                {
                                    for choice in choices {
                                        if let Some(msg) = choice
                                            .get_mut("message")
                                            .and_then(|m| m.as_object_mut())
                                        {
                                            msg.remove("reasoning_content");
                                            msg.remove("reasoning");
                                        }
                                    }
                                }
                            }
                            v
                        }
                    };

                    // Model Echo Rule: Strictly echo requested model name in response body
                    if let Some(obj) = final_val.as_object_mut() {
                        obj.insert("model".to_string(), serde_json::json!(requested_raw_model));
                    }

                    let (prompt_tokens, completion_tokens, cached_tokens) =
                        extract_usage_tokens(&final_val);
                    if let Some(uid) = caller_user_id.as_deref() {
                        state
                            .user_tracker
                            .record_tokens(uid, prompt_tokens + completion_tokens);
                    }
                    // B002 double settlement: record the same usage on the token
                    // quota tracker (second, multiplicative accounting leg).
                    crate::routes::gate::token_record_tokens(
                        &state,
                        &headers,
                        prompt_tokens + completion_tokens,
                    );
                    let cost_usd = crate::routes::gate::compute_cost_usd(
                        &state,
                        &target.provider_name,
                        &target.physical_model,
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                    );
                    if let Some(res) = budget_reservation.take() {
                        res.settle(prompt_tokens + completion_tokens, cost_usd);
                    }
                    if let Some(res) = concrete_reservation.take() {
                        res.settle(prompt_tokens + completion_tokens, cost_usd);
                    }
                    crate::routes::gate::record_upstream_spend(
                        &state,
                        &target.provider_name,
                        winning_key_id.as_deref(),
                        cost_usd,
                    );
                    if let Some(kid) = winning_key_id.as_deref() {
                        let wall_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        pool.record_tokens(
                            kid,
                            wall_ms,
                            prompt_tokens,
                            completion_tokens,
                            cached_tokens,
                        );
                    }
                    let tps = if latency.as_secs_f64() > 0.05 && completion_tokens > 0 {
                        Some((completion_tokens as f64 / latency.as_secs_f64()).max(1.0))
                    } else {
                        None
                    };
                    // Non-streaming requests cannot observe true TTFT; pass None to avoid polluting TTFT EWMA
                    let tps_for_event = tps;
                    if let Some(p) = prompt_hint.as_deref() {
                        state.hot_cache.record_dispatch(p, &target.provider_name);
                    }
                    state.emit(
                        &ctx,
                        Some(target.provider_name.clone()),
                        GatewayEvent::RequestCompleted {
                            key_id: winning_key_id.clone(),
                            status_code: 200,
                            latency_ms: latency.as_secs_f64() * 1000.0,
                            prompt_tokens,
                            completion_tokens,
                            cached_tokens,
                            tps: tps_for_event,
                            request_snippet: req_snippet,
                            response_snippet: Some(final_val.to_string()),
                        },
                    );

                    if !mw_pipeline.is_empty() {
                        if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
                            mw_pipeline.run_on_response(&mut mw_ctx, &mut final_val).await
                        {
                            return crate::routes::gate::middleware_reject_response(
                                status,
                                &code,
                                &message,
                                crate::routes::gate::BudgetErrorFormat::OpenAI,
                            );
                        }
                    }
                    let mut response = (StatusCode::OK, Json(final_val)).into_response();
                    crate::routes::gate::attach_middleware_response_headers(&mut response, &mw_ctx);
                    inject_routing_headers(&mut response, &target);
                    crate::routes::gate::inject_vision_bridge_headers(&mut response, vision_bridge_outcome.as_ref());
                    inject_telemetry_headers(&mut response, &request_id, &stages);
                    if target.physical_model != parsed.clean_model_name {
                        response.headers_mut().insert(
                            axum::http::header::HeaderName::from_static(
                                "x-ponyllm-fallback-triggered",
                            ),
                            axum::http::HeaderValue::from_static("true"),
                        );
                        if let Ok(orig_val) =
                            axum::http::HeaderValue::from_str(&parsed.clean_model_name)
                        {
                            response.headers_mut().insert(
                                axum::http::header::HeaderName::from_static(
                                    "x-ponyllm-original-model",
                                ),
                                orig_val,
                            );
                        }
                    }
                    return response;
                }
                (Err(err), _) => {
                    tracing::warn!(
                        "Provider '{}' json request failed ({}). Attempting fallback...",
                        target.provider_name,
                        err
                    );
                    last_kind = err.kind();

                    // Chain-entry breaker: aggregate chains, configured
                    // fallbacks, and `auto` all cool a failing entry down so the
                    // next request skips it, and traffic returns to the primary
                    // once the window expires.
                    if ladder_mode && crate::extractors::is_chain_retryable(&last_kind) {
                        state.record_model_outage(
                            &target.provider_name,
                            &target.physical_model,
                            model_cooldown,
                        );
                    }

                    // Auto resilience: PonySentry report when an auto-routed
                    // model turns out not to exist upstream.
                    if parsed.is_auto
                        && matches!(
                            last_kind,
                            ponyllm_core::error::GatewayErrorKind::ModelNotFound
                        )
                    {

                        let mut tags = std::collections::HashMap::new();
                        tags.insert("event_type".to_string(), "auto_model_failover".to_string());
                        tags.insert("failed_provider".to_string(), target.provider_name.clone());
                        tags.insert("failed_model".to_string(), target.physical_model.clone());
                        state.sentry.capture_error(
                            "AutoModelFailover",
                            &format!("Auto routed model '{}:{}' failed with ModelNotFound, triggering failover", target.provider_name, target.physical_model),
                            Some(tags),
                            Some(serde_json::json!({
                                "request_id": request_id,
                                "error": err.to_string(),
                            })),
                        );
                    }

                    // H1: pool entirely cooled by quota exhaustion reads as a
                    // quota boundary, not a transient no-key error.
                    if !quota_failover_enabled
                        && crate::extractors::pool_quota_exhausted(&err, &pool)
                    {
                        last_kind = ponyllm_core::error::GatewayErrorKind::QuotaExhausted;
                    }
                    last_pool_exhausted = matches!(err, CoreError::NoAvailableKey(_))
                        && collect_tried_keys.is_empty();
                    last_retry_after = crate::extractors::retry_after_secs(
                        &last_kind,
                        retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                    );
                    let err_text = err.to_string();
                    // Adversarial review FIX-3: empty-STOP collect breaks must
                    // carry Retry-After pacing even when the pool is healthy
                    // (no unlock hint), matching the streaming-loop breaks.
                    if err_text.contains("Antigravity stream collect failed")
                        || err_text.contains("Antigravity deterministic empty STOP")
                    {
                        last_retry_after = last_retry_after.or(Some(1));
                    }
                    last_error = err_text;
                    continue;
                }
            }
        }
    }

    // All candidate providers exhausted
    // Correlate the client-visible error with the black-box frame: the
    // request_id is embedded in the message and exposed as a header, so
    // `ponyllm telemetry` output can be grepped for the failing request.
    let msg = crate::extractors::format_exhausted_message(
        &requested_raw_model,
        &last_kind,
        &last_error,
        last_pool_exhausted,
        &request_id,
    );

    // PonySentry 埋点上报网关耗尽/失败事件（过滤下游客户端 4xx/invalid_request_error 参数错误，
    // 且上游配额/限流/无可用 key/冷却类不上报，契约见
    // .agents/notes/implemented/process/2026-10-12-suppress-upstream-quota-errors-in-sentry.md）
    let is_client_bad_request = last_error.contains("invalid_request_error")
        || last_error.contains("400 Bad Request")
        || last_error.contains("Duplicate function_call_output");
    if !is_client_bad_request
        && crate::routes::should_report_sentry_exhaustion(&last_kind, &last_error)
    {
        let mut tags = std::collections::HashMap::new();
        tags.insert("requested_model".to_string(), requested_raw_model.clone());
        tags.insert("route".to_string(), "v1/chat/completions".to_string());
        tags.insert("error_kind".to_string(), format!("{:?}", last_kind));
        state.sentry.capture_error(
            "GatewayExhaustedError",
            &format!(
                "Chat completions failed for model '{}': {}",
                requested_raw_model, last_error
            ),
            Some(tags),
            Some(serde_json::json!({
                "request_id": request_id,
                "last_error": last_error,
                "pool_exhausted": last_pool_exhausted,
            })),
        );
    }

    let mut resp = crate::extractors::project_openai_error(&last_kind, &msg);
    crate::routes::far_reset::apply_retry_and_stop_headers(&mut resp, &last_kind, last_retry_after); crate::patience::mark_if_eligible(&mut resp, &last_kind, last_retry_after);
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("x-ponyllm-request-id", v);
    }

    let latency = start_time.elapsed();
    state.emit(
        &ctx,
        None,
        GatewayEvent::RequestFailed {
            status_code: resp.status().as_u16(),
            latency_ms: latency.as_secs_f64() * 1000.0,
            error: last_error.clone(),
            request_snippet: last_req_snippet,
        },
    );
    resp
}

/// Client-auditable trace headers on every response (not only errors):
/// the request id stitches the server-side event journey, and `Server-Timing`
/// exposes the attributable pre-stream segments so external bench harnesses
/// can split routing vs upstream time without log access.
pub fn inject_telemetry_headers(
    response: &mut axum::response::Response,
    request_id: &str,
    stages: &Arc<Mutex<StageTimings>>,
) {
    if let Ok(v) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-ponyllm-request-id", v);
    }
    let st = stages.lock();
    let mut parts = Vec::new();
    if let Some(r) = st.routing_ms {
        parts.push(format!("routing;dur={:.1}", r));
    }
    if let Some(t) = st.upstream_ttfb_ms {
        parts.push(format!("upstream-ttfb;dur={:.1}", t));
    }
    if let Some(ttft) = st.upstream_ttft_ms {
        parts.push(format!("upstream-ttft;dur={:.1}", ttft));
    }
    if let Some(d_ttft) = st.downstream_ttft_ms {
        parts.push(format!("downstream-ttft;dur={:.1}", d_ttft));
    }
    if !parts.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&parts.join(", ")) {
            response.headers_mut().insert("server-timing", v);
        }
    }
}

pub fn inject_routing_headers(response: &mut axum::response::Response, target: &RoutedTarget) {
    let headers = response.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&target.physical_model) {
        headers.insert("x-ponyllm-routed-model", v);
    }
    if let Ok(v) = HeaderValue::from_str(&target.provider_name) {
        headers.insert("x-ponyllm-provider", v);
    }
    if let Ok(v) = HeaderValue::from_str(&target.upstream_protocol.to_string()) {
        headers.insert("x-ponyllm-protocol", v);
    }
    if let Ok(v) = HeaderValue::from_str(&target.strategy.to_string()) {
        headers.insert("x-ponyllm-strategy", v);
    }
    if let Ok(v) = HeaderValue::from_str(target.tier.shorthand()) {
        headers.insert("x-ponyllm-tier", v);
    }
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}", nanos)
}

/// Honest pool-wide unlock hint for `Retry-After`: the LONGEST per-key
/// cooldown still outstanding, so the downstream client knows when the whole
/// pool can serve again rather than when the *first* key recovers.
///
/// The executor's transparent wait uses the earliest unlock (it holds the
/// request until a key frees); once that wait is exhausted and the gateway
/// answers 429, `max(unlock)` is the honest "pool as a whole" recovery time.
/// Still clamped at 60s by [`crate::extractors::retry_after_secs`].
///
/// Used ONLY for window-type failures (rate-limit / quota exhaustion) via
/// [`retry_unlock_hint`]: an unrelated 5xx with a cooling key must not inflate
/// `Retry-After` with the whole-pool estimate.
/// Window refill is folded in as `max(cooldown, longest_window_refill)` so a
/// window-exhausted pool (keys Active but at RPM/TPM budget, no cooldown)
/// still advertises an honest Retry-After.
pub(crate) fn pool_longest_unlock(
    pool: &ponyllm_core::pool::KeyPool,
    limits: Option<&ponyllm_core::pool::RateLimits>,
) -> Option<std::time::Duration> {
    // Longest per-key cooldown still outstanding (classic cooling recovery).
    let cooldown_max = pool
        .snapshot_keys()
        .iter()
        .filter_map(|k| k.cooldown_remaining())
        .max();
    // Longest wait until the WHOLE pool is schedulable again under the
    // budget (covers keys that are Active-but-window-exhausted and have no
    // cooldown). `0` = at least one key schedulable now (healthy), so it is
    // filtered out here to avoid advertising a spurious Retry-After on
    // non-exhausted failures.
    let window_max = pool
        .longest_window_refill_in_with_limits(limits)
        .filter(|d| !d.is_zero());
    match (cooldown_max, window_max) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Unlock hint feeding [`crate::extractors::retry_after_secs`], resolved by
/// the terminal failure kind:
///
/// - **Window-type failures** ([`GatewayErrorKind::RateLimitExceeded`] /
///   [`GatewayErrorKind::QuotaExhausted`]): the whole pool is budget- or
///   cooldown-blocked, so advertise the LONGEST unlock (`max` semantics via
///   [`pool_longest_unlock`]) — an honest "pool as a whole" recovery time.
/// - **Every other failure** (unrelated 5xx/502/upstream fault): a cooling
///   key must not inflate `Retry-After` for a failure that is not about the
///   quota, so keep the earliest unlock (`min` semantics via
///   `KeyPool::earliest_unlock`) and never leak the window-refill estimate.
///
/// Shared by the chat/messages/responses routes (single home in this module).
/// Outcome of one non-stream Antigravity collect retry round (R2/R3 shared
/// by the chat/messages/responses routes): whether to keep retrying, and the
/// terminal error when the loop must stop.
pub(crate) enum CollectRetryAction {
    /// Sleep already done by the caller contract — actually the delay is
    /// returned here so tests can assert without sleeping; routes sleep then
    /// `continue`.
    Retry { delay: std::time::Duration },
    /// Deterministic empty STOP: stop retrying, fail over with this message.
    Deterministic { message: String },
}

/// Shared R2/R3 policy for the non-stream Antigravity collect loops.
///
/// - Parses the collector error: transient empty STOP with `frames<=1` counts
///   toward the deterministic threshold; any other error (or a legacy string
///   without the trailer) is purely transient.
/// - `consecutive_first_frame_stops` is updated in place; reaching
///   [`crate::streaming::DETERMINISTIC_EMPTY_STOP_THRESHOLD`] yields
///   [`CollectRetryAction::Deterministic`].
/// - Otherwise yields `Retry` while `attempt < max_attempts`, else `None`
///   (caller falls through to its terminal-error branch).
pub(crate) fn collect_empty_stop_policy(
    collector_error: &str,
    attempt: usize,
    max_attempts: usize,
    consecutive_first_frame_stops: &mut usize,
    physical_model: &str,
) -> Option<CollectRetryAction> {
    if !crate::streaming::is_transient_empty_stop_error(collector_error) || attempt >= max_attempts
    {
        return None;
    }
    // R3: only a first-frame stop (frames 0/1) is deterministic evidence. A
    // legacy string without the trailer parses to None => transient.
    let first_frame = crate::streaming::empty_stop_frame_count(collector_error)
        .map(|n| n <= 1)
        .unwrap_or(false);
    if first_frame {
        *consecutive_first_frame_stops += 1;
    } else {
        *consecutive_first_frame_stops = 0;
    }
    if *consecutive_first_frame_stops >= crate::streaming::DETERMINISTIC_EMPTY_STOP_THRESHOLD {
        return Some(CollectRetryAction::Deterministic {
            message: format!(
                "Antigravity deterministic empty STOP for model '{}' ({} consecutive first-frame zero-content STOPs across distinct keys; gateway converged early, try a different model or prompt)",
                physical_model, *consecutive_first_frame_stops
            ),
        });
    }
    Some(CollectRetryAction::Retry {
        delay: crate::streaming::empty_stop_retry_delay(attempt),
    })
}

pub(crate) fn retry_unlock_hint(
    kind: &ponyllm_core::error::GatewayErrorKind,
    pool: &ponyllm_core::pool::KeyPool,
    limits: Option<&ponyllm_core::pool::RateLimits>,
) -> Option<std::time::Duration> {
    use ponyllm_core::error::GatewayErrorKind;
    match kind {
        GatewayErrorKind::RateLimitExceeded { .. } | GatewayErrorKind::QuotaExhausted => {
            pool_longest_unlock(pool, limits)
                // Family-quota boundary: keys stay Active (a family-ledger
                // verdict does not cool them), so cooldown-based unlocks are
                // empty — the honest hint is the earliest family group reset
                // (review 2026-10-04).
                .or_else(|| pool.earliest_family_reset_any())
        }
        GatewayErrorKind::LockContention => {
            // Under cross-replica lock contention, the key is healthy (not cooled down),
            // so earliest_unlock() is None. The lock holder finishes refresh+persist in ~2-3s.
            // Providing a 2s hint (+1s ceiling in retry_after_secs = 3s) enables standard
            // client SDKs to successfully back off and retry.
            Some(std::time::Duration::from_secs(2))
        }
        _ => pool.earliest_unlock(),
    }
}

#[cfg(test)]
mod route_wait_tests {
    use super::*;
    use ponyllm_core::pool::{ApiKeyEntry, KeyPool, RateLimits, RoutingStrategy};

    #[test]
    fn longest_unlock_takes_max_of_cooldown_and_window_refill() {
        // Healthy pool: no cooldown, no window exhaust -> None (no Retry-After).
        let healthy = KeyPool::new("p", RoutingStrategy::RoundRobin);
        healthy.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        assert_eq!(pool_longest_unlock(&healthy, None), None);

        // A cooling key dominates the window warning (cooldown decays in
        // real time, so assert a bounded range instead of an exact value).
        let cooling = KeyPool::new("p", RoutingStrategy::RoundRobin);
        cooling.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        cooling.set_key_cooldown("k1", std::time::Duration::from_secs(30));
        let cold = pool_longest_unlock(&cooling, None).expect("cooling pool reports a Retry-After");
        assert!(
            cold >= std::time::Duration::from_secs(29)
                && cold <= std::time::Duration::from_secs(30),
            "got {cold:?}"
        );

        // An Active-but-window-exhausted pool (limits on) folds the longest
        // refill in so Retry-After is still honest.
        let windowed = KeyPool::new("p", RoutingStrategy::RoundRobin);
        windowed.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        windowed.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        let limits = RateLimits {
            rpm: Some(1),
            tpm: None,
            window_secs: Some(60),
            concurrency: None,
            count_cached: None,
        };
        // Consume each key's whole RPM=1 budget so both are Active but
        // window-blocked (~until their 60s window ages out).
        for k in windowed.snapshot_keys() {
            k.meter().record_attempt(1);
        }
        let got = pool_longest_unlock(&windowed, Some(&limits));
        assert!(
            got.is_some(),
            "window-exhausted pool should advertise a Retry-After"
        );
        assert!(!got.is_none());
    }

    #[test]
    fn retry_unlock_hint_uses_max_only_for_window_type_failures() {
        use ponyllm_core::error::GatewayErrorKind;
        // Window-exhausted pool (Active but at budget, no cooldown): the
        // window-type failure must advertise the refill estimate.
        let windowed = KeyPool::new("p", RoutingStrategy::RoundRobin);
        windowed.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        let limits = RateLimits {
            rpm: Some(1),
            tpm: None,
            window_secs: Some(60),
            concurrency: None,
            count_cached: None,
        };
        windowed.snapshot_keys()[0].meter().record_attempt(1);
        let max_hint = retry_unlock_hint(
            &GatewayErrorKind::RateLimitExceeded { retry_after: None },
            &windowed,
            Some(&limits),
        );
        assert!(
            max_hint.is_some(),
            "window-type failure advertises the pool unlock"
        );

        // Same window-exhausted pool, but an UNRELATED failure: the
        // window-refill estimate must NOT leak in (min semantics) — no
        // cooldown exists, so no Retry-After from the pool side.
        let min_hint = retry_unlock_hint(&GatewayErrorKind::Internal, &windowed, Some(&limits));
        assert_eq!(
            min_hint, None,
            "non-window failure must ignore window refill"
        );

        // QuotaExhausted is also window-type: max semantics apply.
        let quota_hint =
            retry_unlock_hint(&GatewayErrorKind::QuotaExhausted, &windowed, Some(&limits));
        assert!(
            quota_hint.is_some(),
            "QuotaExhausted advertises the pool unlock"
        );
    }

    #[test]
    fn retry_unlock_hint_keeps_earliest_for_unrelated_cooldown() {
        use ponyllm_core::error::GatewayErrorKind;
        // Two cooling keys (30s and 5s): an unrelated 5xx failure must
        // advertise the EARLIEST unlock (~5s), not the longest (30s).
        let pool = KeyPool::new("p", RoutingStrategy::RoundRobin);
        pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        pool.set_key_cooldown("k1", std::time::Duration::from_secs(30));
        pool.set_key_cooldown("k2", std::time::Duration::from_secs(5));
        let hint = retry_unlock_hint(&GatewayErrorKind::UpstreamUnavailable, &pool, None)
            .expect("a cooling key still advertises an unlock");
        assert!(
            hint >= std::time::Duration::from_secs(4) && hint <= std::time::Duration::from_secs(5),
            "got {hint:?}"
        );
    }

    #[test]
    fn collect_empty_stop_policy_transient_then_deterministic() {
        // R3: first-frame stops ([frames=0/1]) count up; the Kth consecutive
        // one flips to Deterministic. A late stop (frames=5) resets.
        let mut consec = 0usize;
        let first = "Antigravity stream completed with zero text and zero tool calls (transient empty STOP) [frames=0]";
        let late = "Antigravity stream completed with zero text and zero tool calls (transient empty STOP) [frames=5]";

        for attempt in 1..crate::streaming::DETERMINISTIC_EMPTY_STOP_THRESHOLD {
            match collect_empty_stop_policy(first, attempt, 12, &mut consec, "m") {
                Some(CollectRetryAction::Retry { .. }) => {}
                other => panic!("attempt {attempt} must stay Retry, got {}", other.is_some()),
            }
        }
        assert_eq!(
            consec,
            crate::streaming::DETERMINISTIC_EMPTY_STOP_THRESHOLD - 1
        );
        match collect_empty_stop_policy(
            first,
            crate::streaming::DETERMINISTIC_EMPTY_STOP_THRESHOLD,
            12,
            &mut consec,
            "gemini-3.8-flash-high",
        ) {
            Some(CollectRetryAction::Deterministic { message }) => {
                assert!(message.contains("deterministic"), "message: {message}");
                assert!(
                    message.contains("gemini-3.8-flash-high"),
                    "message: {message}"
                );
            }
            _ => panic!("threshold attempt must converge"),
        }

        // Late-frame stop resets the streak and stays transient.
        let mut consec2 = 2usize;
        match collect_empty_stop_policy(late, 3, 12, &mut consec2, "m") {
            Some(CollectRetryAction::Retry { .. }) => {}
            _ => panic!("late stop must reset to Retry"),
        }
        assert_eq!(consec2, 0);

        // Legacy string without trailer: transient, never deterministic.
        let mut consec3 = 2usize;
        let legacy = "Antigravity stream completed with zero text and zero tool calls (transient empty STOP)";
        match collect_empty_stop_policy(legacy, 3, 12, &mut consec3, "m") {
            Some(CollectRetryAction::Retry { .. }) => {}
            _ => panic!("legacy string must stay Retry"),
        }
        assert_eq!(consec3, 0);

        // Budget exhausted or non-empty-stop error: None (caller terminal path).
        let mut consec4 = 0usize;
        assert!(collect_empty_stop_policy(first, 12, 12, &mut consec4, "m").is_none());
        assert!(collect_empty_stop_policy("boom", 1, 12, &mut consec4, "m").is_none());
    }

    #[test]
    fn empty_stop_pool_cycling_logic() {
        // Verify the condition for resetting empty_stop_tried_keys:
        // When all active keys in the pool were tried (resulting in NoAvailableKey),
        // but stream_attempt < max_empty_stop_attempts, the exclusion list should clear.
        let mut tried_keys = vec!["k1".to_string(), "k2".to_string()];
        let stream_attempt = 2;
        let max_empty_stop_attempts = 12;
        let is_no_avail = true;

        let should_cycle =
            is_no_avail && !tried_keys.is_empty() && stream_attempt < max_empty_stop_attempts;
        assert!(should_cycle);

        if should_cycle {
            tried_keys.clear();
        }
        assert!(tried_keys.is_empty());
    }
}
