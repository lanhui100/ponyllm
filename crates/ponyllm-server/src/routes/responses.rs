use crate::extractors::{format_request_snippet, AppJson};
use crate::routes::chat::{inject_routing_headers, inject_telemetry_headers, retry_unlock_hint};
use crate::routes::models::ParsedRequestModel;
use crate::state::AppState;
use crate::streaming::{
    anthropic_sse_to_responses_stream, antigravity_sse_to_openai_stream,
    chat_sse_to_responses_stream, collect_antigravity_sse_to_json, extract_usage_tokens,
    gemini_sse_to_openai_stream, is_transient_empty_stop_error, passthrough_sse, stall_guard,
    wrap_telemetry_sse_stream_with_budget, StreamBudgetSettlement, StreamFailureContext, DEFAULT_TAIL_STALL_IDLE,
};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use parking_lot::Mutex;
use ponyllm_core::error::CoreError;
use ponyllm_core::executor::{
    is_gemini_app2api_target, is_opencode_zen_target, EventSinkCtx, UpstreamExecutor,
};
use ponyllm_core::pool::GatewayRoutingStrategy;
use ponyllm_core::telemetry::{EventCtx, GatewayEvent, StageTimings};
use ponyllm_protocol::openai::responses::CreateResponseRequest;
use ponyllm_protocol::translator::chat_to_antigravity_request;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

pub async fn handle_responses(State(state): State<Arc<AppState>>, headers: HeaderMap, AppJson(req): AppJson<CreateResponseRequest>) -> impl IntoResponse {
    let is_s = req.stream == Some(true);
    crate::patience::run_with_patience(state, headers, req, is_s, crate::patience::PatienceProtocol::OpenAiResponses, |s, h, r| async move { handle_responses_inner(State(s), h, AppJson(r)).await.into_response() }).await
}
async fn handle_responses_inner(State(state): State<Arc<AppState>>, headers: HeaderMap, AppJson(mut req): AppJson<CreateResponseRequest>) -> impl IntoResponse {
    let start_time = Instant::now();
    let request_id = format!("req_{}", uuid_simple());
    let mw_pipeline = state.middleware_pipeline();
    let mut mw_ctx = crate::routes::gate::build_middleware_context(
        &request_id,
        "/v1/responses",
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
            if let Ok(updated) = serde_json::from_value::<CreateResponseRequest>(req_json) {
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
    let endpoint = "/v1/responses".to_string();
    let ctx = EventCtx {
        request_id: request_id.clone(),
        session_id: None,
        model: Some(req.model.clone()),
        endpoint: endpoint.clone(),
        start: start_time,
    };
    let stages = Arc::new(Mutex::new(StageTimings::default()));

    // Client-side validation: empty inputs are a client error
    let is_empty_input = match &req.input {
        ponyllm_protocol::openai::responses::ResponseInput::Text(t) => t.trim().is_empty(),
        ponyllm_protocol::openai::responses::ResponseInput::Items(items) => items.is_empty(),
    };
    if is_empty_input {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": {
                    "message": "input must not be empty",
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
            tags.insert("route".to_string(), "v1/responses".to_string());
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

    // Parse requested model (auto / [1m] / :strategy suffix) and extract prompt
    // hint up front so concurrency-aware budget reservation can estimate tokens.
    let parsed = ParsedRequestModel::parse(&req.model);
    let requested_raw_model = parsed.raw_requested_model.clone();
    let prompt_hint = match &req.input {
        ponyllm_protocol::openai::responses::ResponseInput::Text(t) => Some(t.clone()),
        ponyllm_protocol::openai::responses::ResponseInput::Items(_) => {
            serde_json::to_string(&req.input).ok()
        }
    };
    let prompt_ref = prompt_hint.as_deref();

    // B002 token gate + Item 1 concurrency-aware budget reservation.
    let est_budget_tokens =
        crate::routes::gate::estimate_initial_tokens(prompt_ref, req.max_output_tokens);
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

    let routing_start = Instant::now();
    let header_strategy = headers
        .get("x-pony-strategy")
        .or_else(|| headers.get("x-routing-strategy"))
        .and_then(|h| h.to_str().ok())
        .and_then(|s| GatewayRoutingStrategy::from_str(s).ok());
    let header_thinking = crate::extractors::parse_thinking_header(&headers);
    let mut required_modalities = req.required_modalities();
    let spent_model_patterns =
        crate::routes::gate::spent_model_patterns_for_headers(&state, &headers);
    let mut vision_bridge_outcome: Option<crate::routes::gate::VisionBridgeOutcome> = None;
    let mut initial_res = state.resolve_routed_targets_full(
        &parsed,
        header_strategy,
        prompt_ref,
        crate::extractors::parse_protocol_header(&headers),
        Some(ponyllm_core::pool::UpstreamProtocol::Responses),
        &required_modalities,
    );
    if matches!(
        initial_res,
        Err(ponyllm_core::error::CoreError::UnsupportedModality { .. })
    ) && required_modalities.contains(&"image")
        && state.config.read().vision_bridge.is_active()
    {
        let images = ponyllm_core::extract_responses_images(&req);
        match crate::routes::gate::run_vision_bridge(&state, &images, &headers).await {
            Ok(outcome) => {
                ponyllm_core::rewrite_responses_images(&mut req, &outcome.descriptions);
                vision_bridge_outcome = Some(outcome);
                required_modalities = req.required_modalities();
                initial_res = state.resolve_routed_targets_full(
                    &parsed,
                    header_strategy,
                    prompt_ref,
                    crate::extractors::parse_protocol_header(&headers),
                    Some(ponyllm_core::pool::UpstreamProtocol::Responses),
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
                ponyllm_core::error::CoreError::UnsupportedModality { .. } => {
                    (StatusCode::BAD_REQUEST, "unsupported_modality")
                }
                ponyllm_core::error::CoreError::CapacityExhausted { .. } => {
                    (StatusCode::TOO_MANY_REQUESTS, "capacity_exhausted")
                }
                ponyllm_core::error::CoreError::Internal(ref msg)
                    if msg.contains("No provider configured") =>
                {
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
                let images = ponyllm_core::extract_responses_images(&req);
                match crate::routes::gate::run_vision_bridge(&state, &images, &headers).await {
                    Ok(outcome) => {
                        ponyllm_core::rewrite_responses_images(&mut req, &outcome.descriptions);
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
    // Antigravity is now bridged via Responses -> Chat -> Antigravity.
    let routing_ms = routing_start.elapsed().as_secs_f64() * 1000.0;
    stages.lock().routing_ms = Some(routing_ms);
    state.emit(
        &ctx,
        Some(targets[0].provider_name.clone()),
        GatewayEvent::RouteResolved {
            provider: targets[0].provider_name.clone(),
            translated: targets[0].upstream_protocol
                != ponyllm_core::pool::UpstreamProtocol::Responses,
            routing_ms,
        },
    );

    let mut last_error = String::new();
    let mut last_pool_exhausted = false;
    let mut last_kind = ponyllm_core::error::GatewayErrorKind::Internal;
    let mut last_retry_after: Option<u64> = None;
    let mut last_req_snippet: Option<String> = None;
    let is_streaming = req.stream.unwrap_or(false);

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
        // empty-STOP budget (None), preserve guaranteed 1st dial per fallback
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
        let provider_name = target.provider_name.clone();
        let physical_model = target.physical_model.clone();
        let pool = match state.get_pool(&provider_name) {
            Some(p) => p,
            None => continue,
        };

        // Route to the provider endpoint matching its native protocol,
        // translating when the inbound Responses shape differs from it.
        let max_retries = state.config.read().max_retries;
        let mut target_req = req.clone();
        target_req.model = physical_model.clone();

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
            target_req.reasoning = Some(
                ponyllm_protocol::openai::responses::ResponseReasoningConfig {
                    effort: Some(effective_thinking),
                },
            );
            target_req.sanitize_thinking_extra();
        } else {
            target_req.reasoning_effort = None;
            target_req.reasoning = None;
            target_req.sanitize_thinking_extra();
            target_req.extra.remove("reasoning");
        }

        // Apply thinking-aware output token safeguard:
        // 1. Ensures max_output_tokens is floored to safe minimum if thinking is active to prevent zero-content choking.
        // 2. Clamps against model's declared max_output.
        target_req.max_output_tokens = ponyllm_core::pool::apply_thinking_output_safeguard(
            target_req.max_output_tokens,
            &target.max_output,
            effective_thinking,
        );

        let (target_url, mut req_val) = match target.upstream_protocol {
            ponyllm_core::pool::UpstreamProtocol::Chat => {
                let mut chat_req =
                    match ponyllm_protocol::translator::responses_to_chat_request(&target_req) {
                        Ok(cr) => cr,
                        Err(e) => {
                            last_error = format!("Translation error for {}: {}", provider_name, e);
                            continue;
                        }
                    };
                if effective_thinking.is_active() {
                    chat_req.reasoning_effort = Some(effective_thinking);
                } else {
                    chat_req.reasoning_effort = None;
                    chat_req.extra.remove("reasoning_effort");
                    chat_req.extra.remove("thinking");
                }
                let chat_val = match serde_json::to_value(&chat_req) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error = format!("Serialization error for {}: {}", provider_name, e);
                        continue;
                    }
                };
                (target.chat_completions_url(), chat_val)
            }
            ponyllm_core::pool::UpstreamProtocol::Anthropic => {
                let mut ant_req =
                    match ponyllm_protocol::translator::responses_to_anthropic_request(&target_req)
                    {
                        Ok(ar) => ar,
                        Err(e) => {
                            last_error = format!("Translation error for {}: {}", provider_name, e);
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
                    ant_req.reasoning_effort = None;
                    ant_req.thinking = None;
                    ant_req.output_config = None;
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
                (target.messages_url(), val)
            }
            ponyllm_core::pool::UpstreamProtocol::Responses => {
                // Same-protocol passthrough (contract C1/C2): strip reserved
                // Responses fields (`max_output_tokens` / `metadata` / …) and the
                // global control keys from the flattened `extra` map before
                // serializing, so a client entry cannot override the
                // gateway-computed clamp.
                target_req.extra = ponyllm_protocol::sanitize::sanitize_extra(
                    std::mem::take(&mut target_req.extra),
                    ponyllm_protocol::sanitize::TargetProtocol::OpenAiResponses,
                );
                let val = match serde_json::to_value(&target_req) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error = format!("Invalid JSON for {}: {}", provider_name, e);
                        continue;
                    }
                };
                (target.responses_url(), val)
            }
            ponyllm_core::pool::UpstreamProtocol::Antigravity => {
                let url = target.antigravity_url(is_streaming);
                let thinking = requested_thinking.map(|_| effective_thinking);
                let (ag_project, ag_salt) = state
                    .peek_antigravity_identity(&provider_name)
                    .unwrap_or_else(|| ("aicode-consumers".to_string(), String::new()));
                // First translate Responses request to Chat request, then to Antigravity envelope
                let mut chat_req =
                    match ponyllm_protocol::translator::responses_to_chat_request(&target_req) {
                        Ok(cr) => cr,
                        Err(e) => {
                            last_error = format!(
                                "Translation error (Responses->Chat) for {}: {}",
                                provider_name, e
                            );
                            continue;
                        }
                    };
                if effective_thinking.is_active() {
                    chat_req.reasoning_effort = Some(effective_thinking);
                } else {
                    chat_req.reasoning_effort = None;
                    chat_req.extra.remove("reasoning_effort");
                    chat_req.extra.remove("thinking");
                }
                let val = match chat_to_antigravity_request(
                    &chat_req,
                    &target.physical_model,
                    &ag_project,
                    thinking,
                    &ag_salt,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error = format!(
                            "Translation error (Chat->Antigravity) for {}: {}",
                            provider_name, e
                        );
                        continue;
                    }
                };
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Gemini => {
                let url = target.gemini_url(is_streaming);
                // Explicit-only thinking passthrough (see chat.rs / messages.rs).
                let thinking = requested_thinking.map(|_| effective_thinking);
                // Chat is the single pivot protocol: translate Responses → Chat
                // first, then Chat → native Gemini.
                let mut chat_req =
                    match ponyllm_protocol::translator::responses_to_chat_request(&target_req) {
                        Ok(cr) => cr,
                        Err(e) => {
                            last_error = format!(
                                "Translation error (Responses->Chat) for {}: {}",
                                provider_name, e
                            );
                            continue;
                        }
                    };
                // The route-resolved effort must survive the Responses→Chat hop,
                // otherwise the Gemini thinkingConfig is silently dropped.
                if effective_thinking.is_active() {
                    chat_req.reasoning_effort = Some(effective_thinking);
                } else {
                    chat_req.reasoning_effort = None;
                    chat_req.extra.remove("reasoning_effort");
                    chat_req.extra.remove("thinking");
                }
                let val = match ponyllm_protocol::translator::chat_to_gemini_request(
                    &chat_req,
                    &target.physical_model,
                    thinking,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        last_error = format!(
                            "Translation error (Chat->Gemini) for {}: {}",
                            provider_name, e
                        );
                        continue;
                    }
                };
                (url, val)
            }
            ponyllm_core::pool::UpstreamProtocol::Systemone => {
                last_error = format!(
                    "Systemone protocol cannot be served by responses endpoint for {}",
                    provider_name
                );
                continue;
            }
        };

        // VULN-07/F6: refuse to dial upstream URLs that resolve (or rebind)
        // to metadata/private/CGNAT/benchmark ranges — re-validated here at
        // dial time (cached per host), not only at provider write time.
        if let Err(reason) = state
            .data_plane_egress_guard_for_target(&provider_name, &target.physical_model, &target_url)
            .await
        {
            last_error = reason.to_string();
            last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
            tracing::warn!(provider = %provider_name, url = %target_url, "data-plane egress guard refused upstream; skipping target");
            continue;
        }

        let req_snippet = Some(format_request_snippet(&req_val));
        last_req_snippet = req_snippet.clone();
        let sink_ctx = EventSinkCtx {
            request_id: request_id.clone(),
            endpoint: endpoint.clone(),
            provider: provider_name.clone(),
            model: Some(requested_raw_model.clone()),
            start: start_time,
            stages: stages.clone(),
            request_snippet: req_snippet.clone(),
        };
        let http_client = state.http_client_for_target(&provider_name, &target.physical_model);
        // Egress pool runtime (contract `2026-10-07-egress-pool-contract`):
        // per-attempt exit-IP rotation when the provider configured a pool;
        // both `None` = legacy single-proxy path, byte-identical to before.
        let (egress_pool, egress_clients) =
            state.egress_runtime_for_target(&provider_name, &target.physical_model);
        // Resolve this target's effective short-window budget (provider default
        // merged with the model override) so budget-filtered key selection and
        // the window-exhaustion Retry-After are honest.
        // Resolve the budget under the CLEAN model name (matching pricing and
        // routing): a suffixed request (`deepseek-v4-flash[1m]:economy`) must
        // hit the same model-level rate_limits as the plain name.
        let (rate_limits, ttfb_timeout, retry_policy) = {
            let cfg = state.config.read();
            let rl = cfg
                .providers
                .get(&provider_name)
                .and_then(|p| p.effective_rate_limits(&parsed.clean_model_name));
            (rl, cfg.effective_ttfb_timeout(&provider_name), cfg.effective_retry_policy(&provider_name))
        };
        let empty_stop_tried_keys: Vec<String> = Vec::new();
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
            .with_opencode_zen(is_opencode_zen_target(&provider_name, &target_url))
            .with_gemini_app2api(is_gemini_app2api_target(&provider_name, &target_url))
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
        // Item 6 (P2): Upstream WebSocket persistent pool + incremental delta forwarding
        // with silent Ping/Pong liveness probing and seamless fallback to full HTTP below.
        // Skip WS when an explicit egress proxy pool is configured so proxy routing is never bypassed.
        if state.config.read().responses_ws.enabled
            && egress_pool.is_none()
            && target.upstream_protocol == ponyllm_core::pool::UpstreamProtocol::Responses
        {
            if let Ok(key_entry) = pool.select_key_excluding(&spend_capped_keys) {
                let mut ws_extra: std::collections::HashMap<String, String> =
                    mw_ctx.upstream_headers.iter().cloned().collect();
                // Preserve cascading loop-guard headers (`Via`, `X-Pony-Hops`) on WS upgrade
                let gw_id = state.effective_gateway_node_id();
                let max_hops = state.effective_max_hops();
                if let Ok(lg) = ponyllm_core::check_and_advance_loop_headers(
                    headers.get("via").and_then(|v| v.to_str().ok()),
                    headers.get("x-pony-hops").and_then(|v| v.to_str().ok()),
                    &gw_id,
                    max_hops,
                ) {
                    ws_extra.insert("Via".to_string(), lg.via);
                    ws_extra.insert("X-Pony-Hops".to_string(), lg.hops.to_string());
                }
                let tenant_scope = mw_ctx.gateway_key_id.as_deref();
                let ws_start = std::time::Instant::now();

                if is_streaming {
                    match state
                        .responses_ws_pool
                        .execute_stream(
                            &provider_name,
                            &target_url,
                            &key_entry.api_key,
                            tenant_scope,
                            &ws_extra,
                            &req_val,
                        )
                        .await
                    {
                        Ok(ws_handle) => {
                            if !mw_pipeline.is_empty() {
                                let mut null_val = serde_json::Value::Null;
                                if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
                                    mw_pipeline.run_on_response(&mut mw_ctx, &mut null_val).await
                                {
                                    return crate::routes::gate::middleware_reject_response(
                                        status,
                                        &code,
                                        &message,
                                        crate::routes::gate::BudgetErrorFormat::OpenAI,
                                    );
                                }
                            }
                            if let Some(p) = prompt_ref {
                                state.hot_cache.record_dispatch(p, &provider_name);
                            }
                            state.emit(
                                &ctx,
                                Some(provider_name.clone()),
                                GatewayEvent::StreamStarted {
                                    key_id: Some(key_entry.id.clone()),
                                    request_snippet: req_snippet.clone(),
                                },
                            );
                            let est_prompt_tokens = serde_json::to_string(&req.input)
                                .map(|s| (s.len() as u64 / 4).max(1))
                                .unwrap_or(1);
                            let stream_budget = StreamBudgetSettlement::from_state(
                                &state,
                                &provider_name,
                                &target.physical_model,
                                Some(key_entry.id.clone()),
                                budget_reservation.take(),
                                concrete_reservation.take(),
                            );
                            let failure_ctx = StreamFailureContext {
                                bus: state.event_bus.clone(),
                                ctx: ctx.clone(),
                                provider: provider_name.clone(),
                                stages: stages.clone(),
                                request_snippet: req_snippet.clone(),
                                estimated_prompt_tokens: est_prompt_tokens,
                                attempt_start: Some(ws_start),
                                key_pool: Some(pool.clone()),
                                key_id: Some(key_entry.id.clone()),
                                sentry: Some(state.sentry.clone()),
                            };
                            let raw_stream = Box::pin(futures_util::stream::unfold(
                                ws_handle.rx,
                                |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
                            ));
                            let monitored = wrap_telemetry_sse_stream_with_budget(
                                Box::pin(stall_guard(raw_stream, DEFAULT_TAIL_STALL_IDLE)),
                                failure_ctx,
                                Some(stream_budget),
                            );
                            let tracked_body = axum::body::Body::from_stream(monitored);
                            let body = if !mw_pipeline.is_empty() {
                                crate::routes::gate::wrap_sse_body_with_middleware(
                                    tracked_body,
                                    mw_pipeline.clone(),
                                    mw_ctx.clone(),
                                )
                            } else {
                                tracked_body
                            };
                            let builder = axum::response::Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("cache-control", "no-cache")
                                .header("x-pony-transport", "websocket")
                                .header(
                                    "x-pony-ws-reused",
                                    if ws_handle.reused_connection { "true" } else { "false" },
                                )
                                .header(
                                    "x-pony-ws-incremental",
                                    if ws_handle.incremental_delta { "true" } else { "false" },
                                );
                            if let Ok(mut resp) = builder.body(body) {
                                crate::routes::gate::attach_middleware_response_headers(&mut resp, &mw_ctx);
                                inject_routing_headers(&mut resp, &target);
                                crate::routes::gate::inject_vision_bridge_headers(&mut resp, vision_bridge_outcome.as_ref());
                                inject_telemetry_headers(&mut resp, &request_id, &stages);
                                return resp;
                            }
                        }
                        Err(err) => {
                            tracing::info!(
                                provider = %provider_name,
                                error = %err,
                                "Responses WS streaming unavailable; falling back seamlessly to HTTP"
                            );
                        }
                    }
                } else {
                    match state
                        .responses_ws_pool
                        .execute_json(
                            &provider_name,
                            &target_url,
                            &key_entry.api_key,
                            tenant_scope,
                            &ws_extra,
                            &req_val,
                        )
                        .await
                    {
                        Ok(mut ws_res) => {
                            let latency = ws_start.elapsed();
                            let (prompt_tokens, completion_tokens, cached_tokens) =
                                extract_usage_tokens(&ws_res.response_body);
                            if let Some(ref uid) = mw_ctx.user_id {
                                state.user_tracker.record_tokens(
                                    uid,
                                    prompt_tokens + completion_tokens,
                                );
                            }
                            crate::routes::gate::token_record_tokens(
                                &state,
                                &headers,
                                prompt_tokens + completion_tokens,
                            );
                            let cost_usd = crate::routes::gate::compute_cost_usd(
                                &state,
                                &provider_name,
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
                                &provider_name,
                                Some(key_entry.id.as_str()),
                                cost_usd,
                            );
                            let wall_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            pool.record_tokens(
                                &key_entry.id,
                                wall_ms,
                                prompt_tokens,
                                completion_tokens,
                                cached_tokens,
                            );
                            if let Some(p) = prompt_ref {
                                state.hot_cache.record_dispatch(p, &provider_name);
                            }
                            state.emit(
                                &ctx,
                                Some(provider_name.clone()),
                                GatewayEvent::RequestCompleted {
                                    key_id: Some(key_entry.id.clone()),
                                    status_code: 200,
                                    latency_ms: latency.as_secs_f64() * 1000.0,
                                    prompt_tokens,
                                    completion_tokens,
                                    cached_tokens,
                                    tps: None,
                                    request_snippet: req_snippet.clone(),
                                    response_snippet: Some(ws_res.response_body.to_string()),
                                },
                            );
                            // Model Echo Rule
                            if let Some(obj) = ws_res.response_body.as_object_mut() {
                                obj.insert("model".to_string(), serde_json::json!(requested_raw_model));
                            }
                            if !mw_pipeline.is_empty() {
                                if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
                                    mw_pipeline
                                        .run_on_response(&mut mw_ctx, &mut ws_res.response_body)
                                        .await
                                {
                                    return crate::routes::gate::middleware_reject_response(
                                        status,
                                        &code,
                                        &message,
                                        crate::routes::gate::BudgetErrorFormat::OpenAI,
                                    );
                                }
                            }
                            let mut resp = (axum::http::StatusCode::OK, axum::Json(ws_res.response_body))
                                .into_response();
                            let hm = resp.headers_mut();
                            hm.insert("x-pony-transport", axum::http::HeaderValue::from_static("websocket"));
                            hm.insert(
                                "x-pony-ws-reused",
                                axum::http::HeaderValue::from_static(if ws_res.reused_connection {
                                    "true"
                                } else {
                                    "false"
                                }),
                            );
                            hm.insert(
                                "x-pony-ws-incremental",
                                axum::http::HeaderValue::from_static(if ws_res.incremental_delta {
                                    "true"
                                } else {
                                    "false"
                                }),
                            );
                            crate::routes::gate::attach_middleware_response_headers(&mut resp, &mw_ctx);
                            inject_routing_headers(&mut resp, &target);
                            crate::routes::gate::inject_vision_bridge_headers(&mut resp, vision_bridge_outcome.as_ref());
                            inject_telemetry_headers(&mut resp, &request_id, &stages);
                            return resp;
                        }
                        Err(err) => {
                            tracing::info!(
                                provider = %provider_name,
                                error = %err,
                                "Responses WS JSON unavailable; falling back seamlessly to HTTP"
                            );
                        }
                    }
                }
            }
        }

        // Handle streaming request: pass through upstream SSE unchanged
        if is_streaming {
            if state.config.read().pre_commit_total_timeout_secs.is_some() {
            if let Some(deadline) = target_deadline {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(
                        provider = %provider_name,
                        "Pre-commit wall-clock budget exhausted before responses stream attempt; skipping target"
                    );
                    last_kind = ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                    last_error = format!(
                        "Pre-commit wall-clock budget ({}s) exhausted before responses stream on '{}'",
                        empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                        provider_name
                    );
                    last_retry_after = last_retry_after.or(Some(1));
                    continue;
                }
            }
            }
            match executor
                .execute_stream_request_with_timing_and_key(&target_url, &req_val)
                .await
            {
                Ok((upstream_resp, attempt_start, winning_key_id)) => {
                    if let Some(p) = prompt_ref {
                        state.hot_cache.record_dispatch(p, &provider_name);
                    }
                    state.emit(
                        &ctx,
                        Some(provider_name.clone()),
                        GatewayEvent::StreamStarted {
                            key_id: Some(winning_key_id.clone()),
                            request_snippet: req_snippet.clone(),
                        },
                    );

                    let est_prompt_tokens = serde_json::to_string(&req.input)
                        .map(|s| (s.len() as u64 / 4).max(1))
                        .unwrap_or(1);

                    let stream_budget = StreamBudgetSettlement::from_state(
                        &state,
                        &provider_name,
                        &target.physical_model,
                        Some(winning_key_id.clone()),
                        budget_reservation.take(),
                        concrete_reservation.take(),
                    );
                    let failure_ctx = StreamFailureContext {
                        bus: state.event_bus.clone(),
                        ctx: ctx.clone(),
                        provider: provider_name.clone(),
                        stages: stages.clone(),
                        request_snippet: req_snippet.clone(),
                        estimated_prompt_tokens: est_prompt_tokens,
                        attempt_start: Some(attempt_start),
                        key_pool: Some(pool.clone()),
                        key_id: Some(winning_key_id),
                        sentry: Some(state.sentry.clone()),
                    };
                    // Same-protocol upstreams stream through untouched;
                    // mismatched natives are translated into Responses events.
                    let body = match target.upstream_protocol {
                        ponyllm_core::pool::UpstreamProtocol::Chat => {
                            let stream = chat_sse_to_responses_stream(
                                stall_guard(upstream_resp.bytes_stream(), DEFAULT_TAIL_STALL_IDLE),
                                &target.physical_model,
                            );
                            let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                            axum::body::Body::from_stream(monitored)
                        }
                        ponyllm_core::pool::UpstreamProtocol::Anthropic => {
                            let stream = anthropic_sse_to_responses_stream(
                                stall_guard(upstream_resp.bytes_stream(), DEFAULT_TAIL_STALL_IDLE),
                                &target.physical_model,
                            );
                            let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                            axum::body::Body::from_stream(monitored)
                        }
                        ponyllm_core::pool::UpstreamProtocol::Responses => {
                            let stream = passthrough_sse(stall_guard(
                                upstream_resp.bytes_stream(),
                                DEFAULT_TAIL_STALL_IDLE,
                            ));
                            let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                            axum::body::Body::from_stream(monitored)
                        }
                        ponyllm_core::pool::UpstreamProtocol::Antigravity => {
                            let chat_stream = antigravity_sse_to_openai_stream(
                                stall_guard(upstream_resp.bytes_stream(), DEFAULT_TAIL_STALL_IDLE),
                                &target.physical_model,
                            );
                            let stream =
                                chat_sse_to_responses_stream(chat_stream, &target.physical_model);
                            let monitored = wrap_telemetry_sse_stream_with_budget(stream, failure_ctx, Some(stream_budget));
                            axum::body::Body::from_stream(monitored)
                        }
                        ponyllm_core::pool::UpstreamProtocol::Gemini => {
                            let chat_stream = gemini_sse_to_openai_stream(
                                stall_guard(upstream_resp.bytes_stream(), DEFAULT_TAIL_STALL_IDLE),
                                &target.physical_model,
                            );
                            let stream =
                                chat_sse_to_responses_stream(chat_stream, &target.physical_model);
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
                    return resp;
                }
                Err(err) => {
                    tracing::warn!(
                        "Provider '{}' responses stream failed ({}). Attempting fallback...",
                        provider_name,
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
                        && empty_stop_tried_keys.is_empty();
                    last_retry_after = crate::extractors::retry_after_secs(
                        &last_kind,
                        retry_unlock_hint(&last_kind, &pool, rate_limits.as_ref()),
                    );
                    last_error = err.to_string();
                    continue;
                }
            }
        }

        let mut collect_tried_keys: Vec<String> = spend_capped_keys.clone();
        let (upstream_result, winning_key_id) = if target.upstream_protocol
            == ponyllm_core::pool::UpstreamProtocol::Antigravity
        {
            // Unified attempt budget (contract `2026-10-07-empty-stop-budget-
            // contract` ruling 4): shared with chat / messages — also fixes the
            // previous formula missing the per-key multiplier.
            let max_empty_stop_attempts = crate::streaming::empty_stop_attempt_budget(
                pool.total_key_count(),
                executor.max_retries,
            );
            // R2/R3: same policy as chat.rs (fresh key + fresh requestId,
            // deterministic early convergence).
            let mut collect_attempt = 0usize;
            let mut collect_req_val = req_val.clone();
            let mut collect_consecutive_first_frame: usize = 0;
            loop {
                collect_attempt += 1;
                // Wall-clock gate (contract ruling 7): shared request-level
                // deadline; never dial with no budget left.
                let remaining_c = target_deadline
                    .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                if collect_attempt > 1 {
                    if let Some(r) = remaining_c {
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
                .with_opencode_zen(is_opencode_zen_target(&provider_name, &target_url))
                .with_gemini_app2api(is_gemini_app2api_target(&provider_name, &target_url))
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
                                match crate::routes::chat::collect_empty_stop_policy(
                                    &e,
                                    collect_attempt,
                                    max_empty_stop_attempts,
                                    &mut collect_consecutive_first_frame,
                                    &target.physical_model,
                                ) {
                                    Some(crate::routes::chat::CollectRetryAction::Retry {
                                        delay,
                                    }) => {
                                        tracing::warn!(
                                            provider = %provider_name,
                                            key_id = %kid,
                                            error = %e,
                                            collect_attempt,
                                            max_empty_stop_attempts,
                                            backoff_ms = delay.as_millis() as u64,
                                            "Non-stream Antigravity collect hit transient empty STOP in Responses route; backing off and retrying"
                                        );
                                        tokio::time::sleep(
                                            remaining_c.map_or(delay, |r| delay.min(r)),
                                        )
                                        .await;
                                        ponyllm_protocol::translator::refresh_antigravity_request_ids(&mut collect_req_val);
                                    }
                                    Some(
                                        crate::routes::chat::CollectRetryAction::Deterministic {
                                            message,
                                        },
                                    ) => {
                                        tracing::warn!(
                                            provider = %provider_name,
                                            collect_attempt,
                                            collect_consecutive_first_frame,
                                            "Non-stream Antigravity collect hit deterministic empty STOP in Responses route; converging early to trigger failover"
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
                                            provider = %provider_name,
                                            error = %e,
                                            "Antigravity stream collection failed in Responses route"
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
                                    provider = %provider_name,
                                    error = %e,
                                    "Antigravity stream collection failed in Responses route"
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
                            let remaining_now = target_deadline
                                .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                            if let Some(r) = remaining_now {
                                if r.is_zero() {
                                    last_kind =
                                        ponyllm_core::error::GatewayErrorKind::UpstreamUnavailable;
                                    last_error = format!(
                                        "Antigravity stream collect failed: empty-STOP retry wall-clock budget ({}s) exhausted after {} attempts",
                                        empty_stop_budget.map(|b| b.as_secs()).unwrap_or(0),
                                        collect_attempt - 1
                                    );
                                    break (Err(CoreError::Internal(last_error.clone())), None);
                                }
                            }
                            let delay = crate::streaming::empty_stop_retry_delay(collect_attempt);
                            tracing::warn!(
                                provider = %provider_name,
                                collect_attempt,
                                max_empty_stop_attempts,
                                backoff_ms = delay.as_millis() as u64,
                                "All eligible keys cycled during non-stream Antigravity empty-STOP retries in Responses route; resetting exclusion list to retry across pool with backoff"
                            );
                            collect_tried_keys.clear();
                            tokio::time::sleep(remaining_now.map_or(delay, |r| delay.min(r))).await;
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
            &provider_name,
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
                                provider = %provider_name,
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
                let mut resp_val = match target.upstream_protocol {
                    ponyllm_core::pool::UpstreamProtocol::Chat => {
                        let chat_resp: ponyllm_protocol::openai::chat::ChatCompletionResponse =
                            match serde_json::from_value(resp_val) {
                                Ok(cr) => cr,
                                Err(e) => {
                                    last_error = format!(
                                        "Invalid Chat response from {}: {}",
                                        provider_name, e
                                    );
                                    continue;
                                }
                            };
                        let resp_obj =
                            match ponyllm_protocol::translator::chat_to_responses_response(
                                &chat_resp,
                            ) {
                                Ok(ro) => ro,
                                Err(e) => {
                                    last_error = format!("Translation error: {}", e);
                                    continue;
                                }
                            };
                        match serde_json::to_value(&resp_obj) {
                            Ok(v) => v,
                            Err(e) => {
                                last_error = format!("Serialization error: {}", e);
                                continue;
                            }
                        }
                    }
                    ponyllm_core::pool::UpstreamProtocol::Anthropic => {
                        let ant_resp: ponyllm_protocol::anthropic::messages::MessageResponse =
                            match serde_json::from_value(resp_val) {
                                Ok(ar) => ar,
                                Err(e) => {
                                    last_error = format!(
                                        "Invalid Anthropic response from {}: {}",
                                        provider_name, e
                                    );
                                    continue;
                                }
                            };
                        let resp_obj =
                            match ponyllm_protocol::translator::anthropic_to_responses_response(
                                &ant_resp,
                            ) {
                                Ok(ro) => ro,
                                Err(e) => {
                                    last_error = format!("Translation error: {}", e);
                                    continue;
                                }
                            };
                        match serde_json::to_value(&resp_obj) {
                            Ok(v) => v,
                            Err(e) => {
                                last_error = format!("Serialization error: {}", e);
                                continue;
                            }
                        }
                    }
                    ponyllm_core::pool::UpstreamProtocol::Responses => resp_val,
                    ponyllm_core::pool::UpstreamProtocol::Antigravity => {
                        let chat_resp_val =
                            ponyllm_protocol::translator::antigravity_to_chat_response(
                                &resp_val,
                                &target.physical_model,
                            );
                        let chat_resp: ponyllm_protocol::openai::chat::ChatCompletionResponse =
                            match serde_json::from_value(chat_resp_val) {
                                Ok(cr) => cr,
                                Err(e) => {
                                    last_error = format!(
                                        "Invalid Antigravity translated Chat response from {}: {}",
                                        provider_name, e
                                    );
                                    continue;
                                }
                            };
                        let resp_obj =
                            match ponyllm_protocol::translator::chat_to_responses_response(
                                &chat_resp,
                            ) {
                                Ok(ro) => ro,
                                Err(e) => {
                                    last_error = format!("Translation error: {}", e);
                                    continue;
                                }
                            };
                        match serde_json::to_value(&resp_obj) {
                            Ok(v) => v,
                            Err(e) => {
                                last_error = format!("Serialization error: {}", e);
                                continue;
                            }
                        }
                    }
                    ponyllm_core::pool::UpstreamProtocol::Gemini => {
                        // Native Gemini → Chat pivot → Responses object, mirroring
                        // the Antigravity arm above.
                        let chat_resp_val = ponyllm_protocol::translator::gemini_to_chat_response(
                            &resp_val,
                            &target.physical_model,
                        );
                        let chat_resp: ponyllm_protocol::openai::chat::ChatCompletionResponse =
                            match serde_json::from_value(chat_resp_val) {
                                Ok(cr) => cr,
                                Err(e) => {
                                    last_error = format!(
                                        "Invalid Gemini translated Chat response from {}: {}",
                                        provider_name, e
                                    );
                                    continue;
                                }
                            };
                        let resp_obj = match ponyllm_protocol::translator::chat_to_responses_response(
                            &chat_resp,
                        ) {
                            Ok(ro) => ro,
                            Err(e) => {
                                last_error = format!("Translation error: {}", e);
                                continue;
                            }
                        };
                        match serde_json::to_value(&resp_obj) {
                            Ok(v) => v,
                            Err(e) => {
                                last_error = format!("Serialization error: {}", e);
                                continue;
                            }
                        }
                    }
                    ponyllm_core::pool::UpstreamProtocol::Systemone => resp_val,
                };
                let latency = start_time.elapsed();
                let (prompt_tokens, completion_tokens, cached_tokens) =
                    extract_usage_tokens(&resp_val);
                if let Some(uid) = caller_user_id.as_deref() {
                    state
                        .user_tracker
                        .record_tokens(uid, prompt_tokens + completion_tokens);
                }
                // B002 double settlement: token-leg accounting.
                crate::routes::gate::token_record_tokens(
                    &state,
                    &headers,
                    prompt_tokens + completion_tokens,
                );
                let cost_usd = crate::routes::gate::compute_cost_usd(
                    &state,
                    &provider_name,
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
                    &provider_name,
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
                if let Some(p) = prompt_ref {
                    state.hot_cache.record_dispatch(p, &provider_name);
                }
                state.emit(
                    &ctx,
                    Some(provider_name.clone()),
                    GatewayEvent::RequestCompleted {
                        key_id: winning_key_id.clone(),
                        status_code: 200,
                        latency_ms: latency.as_secs_f64() * 1000.0,
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                        tps,
                        request_snippet: req_snippet.clone(),
                        response_snippet: Some(resp_val.to_string()),
                    },
                );

                // Model Echo Rule: strictly echo requested model name in response body
                if let Some(obj) = resp_val.as_object_mut() {
                    obj.insert("model".to_string(), serde_json::json!(requested_raw_model));
                }

                if !mw_pipeline.is_empty() {
                    if let ponyllm_core::MiddlewareAction::Reject { status, code, message } =
                        mw_pipeline.run_on_response(&mut mw_ctx, &mut resp_val).await
                    {
                        return crate::routes::gate::middleware_reject_response(
                            status,
                            &code,
                            &message,
                            crate::routes::gate::BudgetErrorFormat::OpenAI,
                        );
                    }
                }
                let mut response = (StatusCode::OK, Json(resp_val)).into_response();
                crate::routes::gate::attach_middleware_response_headers(&mut response, &mw_ctx);
                inject_routing_headers(&mut response, &target);
                crate::routes::gate::inject_vision_bridge_headers(&mut response, vision_bridge_outcome.as_ref());
                inject_telemetry_headers(&mut response, &request_id, &stages);
                return response;
            }
            (Err(err), _) => {
                tracing::warn!(
                    "Provider '{}' responses request failed ({}). Attempting fallback...",
                    provider_name,
                    err
                );
                last_kind = err.kind();

                // Chain-entry breaker: aggregate chains, configured fallbacks,
                // and `auto` all cool a failing entry down so the next request
                // skips it, and traffic returns to the primary once the window
                // expires.
                if ladder_mode && crate::extractors::is_chain_retryable(&last_kind) {
                    state.record_model_outage(
                        &target.provider_name,
                        &target.physical_model,
                        model_cooldown,
                    );
                }

                // Auto resilience: PonySentry report when an auto-routed model
                // turns out not to exist upstream.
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
                if !quota_failover_enabled && crate::extractors::pool_quota_exhausted(&err, &pool) {
                    last_kind = ponyllm_core::error::GatewayErrorKind::QuotaExhausted;
                }
                last_pool_exhausted =
                    matches!(err, CoreError::NoAvailableKey(_)) && collect_tried_keys.is_empty();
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
        tags.insert("route".to_string(), "v1/responses".to_string());
        tags.insert("error_kind".to_string(), format!("{:?}", last_kind));
        state.sentry.capture_error(
            "GatewayExhaustedError",
            &format!(
                "Responses request failed for model '{}': {}",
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

    let mut err_resp = crate::routes::far_reset::project_responses_error(&last_kind, &msg, last_retry_after);
    crate::routes::far_reset::apply_retry_and_stop_headers(&mut err_resp, &last_kind, last_retry_after); crate::patience::mark_if_eligible(&mut err_resp, &last_kind, last_retry_after);
    inject_telemetry_headers(&mut err_resp, &request_id, &stages);

    let latency = start_time.elapsed();
    state.emit(
        &ctx,
        None,
        GatewayEvent::RequestFailed {
            status_code: err_resp.status().as_u16(),
            latency_ms: latency.as_secs_f64() * 1000.0,
            error: last_error.clone(),
            request_snippet: last_req_snippet,
        },
    );
    err_resp
}

fn uuid_simple() -> String {
    use std::time::SystemTime;
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}", now)
}
