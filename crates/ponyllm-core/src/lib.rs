//! ponyllm-core: Core runtime, key pooling, failover and telemetry.

pub mod budget;
pub mod discovery;
pub mod endpoints;
pub mod error;
pub mod executor;
pub mod jwt;
pub mod masking;
pub mod middleware;
pub mod otlp_exporter;
pub mod password;
pub mod pool;
pub mod responses_ws;
pub mod routing_group;
pub mod sentry;
pub mod telemetry;
pub mod vision_bridge;
pub mod token_quota;
pub mod transport_resilience;
pub mod user;

pub use budget::{
    gateway_key_entity, micro_usd_to_usd, now_unix_secs, upstream_key_entity,
    upstream_provider_entity, usd_to_micro_usd_ceil, BudgetPeriod, BudgetRefusal,
    BudgetReservation, BudgetRule, BudgetTracker, SpendCapConfig,
};
pub use discovery::{resolve_config_path, resolve_config_path_from};
pub use endpoints::{
    canonicalize_model_name, model_aliases, normalize_chat_completions_url, normalize_gemini_url,
    normalize_messages_url, normalize_responses_url, normalize_systemone_url,
    same_model_modulo_free_suffix, strip_free_suffix,
};
pub use error::{CoreError, GatewayErrorKind, Result};
pub use executor::*;
pub use jwt::{Claims, JwtError};
pub use masking::{
    build_masking_middleware, BidirectionalMaskingMiddleware, CustomMaskRule, MaskingConfig,
    MaskingEngine, MaskingSession, StreamUnmasker,
};
pub use middleware::{
    ContentFilterMiddleware, DataPlaneMiddleware, HeaderInjectMiddleware, HookFuture,
    MaxTokensClampMiddleware, MiddlewareAction, MiddlewareContext, MiddlewareEntryConfig,
    MiddlewarePipeline, RequestAuditTagMiddleware, SystemPromptInjectMiddleware,
    DEFAULT_HOOK_TIMEOUT, DEFAULT_SSE_HOOK_TIMEOUT,
};
pub use pool::*;
pub use responses_ws::{
    build_ws_create_frame, http_url_to_ws_url, ResponsesWsConfig, ResponsesWsError,
    ResponsesWsJsonResult, ResponsesWsPool, ResponsesWsStreamHandle,
};
pub use otlp_exporter::{
    build_otlp_export_payload, is_valid_otlp_endpoint, span_from_event_envelope, EnqueueOutcome,
    OtlpAttrValue, OtlpConfig, OtlpExporter, OtlpExporterStats, OtlpSpanRecord, SpanPriority,
};
pub use vision_bridge::{
    build_anthropic_vision_request, build_openai_vision_request, extract_anthropic_images,
    extract_chat_images, extract_responses_images, extract_vision_description_from_json,
    rewrite_anthropic_images, rewrite_chat_images, rewrite_responses_images, validate_image_url,
    ExtractedImage, VisionBridgeConfig,
};
pub use routing_group::{
    build_system_one_classifier_prompt, classify_prompt_heuristic, expand_routing_group,
    parse_system_one_intent_label, validate_routing_groups, ExpandedRoutingGroup,
    IntentClassification, IntentClassifierMode, IntentRoutingConfig, IntentRule,
    RoutingGroupError, RoutingGroupRuntime, RoutingGroupSpec, RoutingGroupStrategy,
    RoutingGroupTarget, GROUP_TARGET_PREFIX, MAX_ROUTING_GROUP_DEPTH,
};
pub use telemetry::*;
pub use token_quota::{TokenQuotaError, TokenQuotaTracker};
pub use transport_resilience::{
    check_and_advance_loop_headers, is_h2_or_tls_downgrade_error, is_h2_or_tls_downgrade_message,
    is_off_until_active, now_unix_secs_i64, rewrite_url_with_base, BaseUrlHealthTracker,
    Http1FallbackRegistry, LoopDetectedError, LoopGuardForwardHeaders, DEFAULT_HTTP1_FALLBACK_TTL,
    DEFAULT_MAX_HOPS,
};
pub use user::{
    role_has_permission, role_permissions, Permission, UserCheckError, UserEntry, UserQuotaTracker,
    UserRole,
};
