//! Red-phase acceptance tests — gemini-app2api 上游会话身份 `x-session-id`
//! 的转发 / 派生契约。
//!
//! 冻结契约（实现方按此实现）：
//! 1. `is_gemini_app2api_target(provider_name, target_url)`：provider 名或 url
//!    小写后包含 `app2api` → true。
//! 2. `resolve_app2api_downstream_session(&HeaderMap)`：按
//!    `SESSION_HEADER_PRIORITY`（`x-opencode-session`,`x-pony-session`,
//!    `x-session-affinity`,`x-session-id`）顺序取第一个 trim 后符合
//!    `^[A-Za-z0-9_-]{1,128}$` 的值。
//! 3. `derive_app2api_session_id(&Value)`：取 `messages` 中第一条
//!    `role=="user"` 的 content（字符串直取；数组拼 `text`/`input_text` 的
//!    `text`），trim 后空 → None；否则 `pl-` + `sha256_hex(content)[..32]`。
//! 4. `UpstreamExecutor::with_gemini_app2api(bool)`（默认 false）。开启且非
//!    zen 时 `build_headers` 加 `x-session-id`：优先显式下游会话头值，否则
//!    `derive_app2api_session_id(body)`；都没有则不插。随机生成的
//!    `ses_…` 会话 id **不得**被转发。
//!
//! 为什么走 loopback wire：`build_headers` 是私有 inherent 方法，外部集成测试
//! 无法直接调用；本文件因此对每个观察点各打一次真实上游尝试到绑定
//! `127.0.0.1:0` 的 axum mock —— 不出网、不放大生产面。
//!
//! 红相纪律：真断言，无 `#[ignore]`，无空体，不同义反复。

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::{routing::post, Router};
use ponyllm_core::executor::{
    derive_app2api_session_id, is_gemini_app2api_target, resolve_app2api_downstream_session,
    UpstreamExecutor,
};
use ponyllm_core::pool::{ApiKeyEntry, KeyPool, RoutingStrategy};
use serde_json::{json, Value};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

/// Minimal valid SSE frame so the streaming executor treats the mock as success.
const SSE_FRAME: &str = "data: {\"id\":\"chatcmpl-a2a\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";

type CapturedHeaders = Arc<Mutex<Vec<HeaderMap>>>;

/// Loopback mock: records every received header map, answers 200 + SSE.
async fn spawn_header_mock() -> (String, CapturedHeaders) {
    let captured: CapturedHeaders = Arc::new(Mutex::new(Vec::new()));
    let cap = captured.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, _body: String| {
            let cap = cap.clone();
            async move {
                cap.lock().unwrap().push(headers);
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    SSE_FRAME,
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/v1/chat/completions"), captured)
}

fn app2api_executor(downstream: &[(&str, &str)], enabled: bool) -> UpstreamExecutor {
    let pool = Arc::new(KeyPool::new("gemini-app2api", RoutingStrategy::RoundRobin));
    pool.add_key(ApiKeyEntry::new("k1", "sk-test", 1, 10));
    UpstreamExecutor::new(pool, 1)
        .with_downstream_headers(&header_map(downstream))
        .with_gemini_app2api(enabled)
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        let key = HeaderName::from_str(name)
            .unwrap_or_else(|e| panic!("test fixture header name `{name}` is invalid: {e}"));
        let val = HeaderValue::from_str(value)
            .unwrap_or_else(|e| panic!("test fixture header `{name}` is not a valid value: {e}"));
        map.insert(key, val);
    }
    map
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn observed(headers: &HeaderMap) -> Vec<&str> {
    headers.keys().map(|k| k.as_str()).collect()
}

/// `pl-` + exactly 32 lowercase hex chars (35 bytes total).
fn is_derived_session_shape(value: &str) -> bool {
    match value.strip_prefix("pl-") {
        Some(rest) => {
            rest.len() == 32
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        }
        None => false,
    }
}

fn user_payload(content: Value) -> Value {
    json!({
        "model": "gemini-2.5-flash",
        "messages": [{"role": "user", "content": content}],
        "stream": true
    })
}

// ---------------------------------------------------------------------------
// A. is_gemini_app2api_target 真值表
// ---------------------------------------------------------------------------

#[test]
fn a1_is_gemini_app2api_target_truth_table() {
    // Arrange: (provider, url, expected)
    let table: &[(&str, &str, bool)] = &[
        ("gemini-app2api", "http://127.0.0.1:18989/v1", true),
        ("gemini-app2api", "http://127.0.0.1:18989/v1", true),
        ("GEMINI-APP2API", "http://127.0.0.1:18989/v1", true),
        ("Gemini-App2Api", "http://127.0.0.1:18989/v1", true),
        ("x", "https://h/app2api/v1", true),
        ("x", "HTTPS://H/APP2API/v1", true),
        (
            "gemini",
            "https://generativelanguage.googleapis.com/v1beta",
            false,
        ),
        ("opencode-zen", "https://opencode.ai/zen/v1", false),
        ("", "https://example.com/v1", false),
    ];

    for (provider, url, expected) in table {
        // Act
        let got = is_gemini_app2api_target(provider, url);
        // Assert
        assert_eq!(
            got, *expected,
            "is_gemini_app2api_target({provider:?}, {url:?}) must be {expected}, got {got}"
        );
    }
}

// ---------------------------------------------------------------------------
// B. derive_app2api_session_id
// ---------------------------------------------------------------------------

#[test]
fn b1_derive_shape_and_length() {
    // Arrange
    let body = json!({
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hello world"}
        ]
    });

    // Act
    let derived = derive_app2api_session_id(&body);

    // Assert
    let derived = derived.expect("first user message must yield a derived session id");
    assert!(
        is_derived_session_shape(&derived),
        "derived session id must be `pl-` + 32 lowercase hex (35 chars), got {derived:?}"
    );
    assert_eq!(
        derived.len(),
        35,
        "derived id must be 35 chars, got {derived:?}"
    );
}

#[test]
fn b2_derive_is_stable_and_content_sensitive() {
    // Arrange
    let body = user_payload(json!("hello world"));
    let other = user_payload(json!("hello world!"));
    let appended = json!({
        "messages": [
            {"role": "user", "content": "hello world"},
            {"role": "assistant", "content": "sure"},
            {"role": "tool", "content": "{\"ok\":true}"},
            {"role": "user", "content": "second turn"}
        ]
    });

    // Act
    let first = derive_app2api_session_id(&body).expect("user message must derive");
    let second = derive_app2api_session_id(&body).expect("user message must derive");
    let changed = derive_app2api_session_id(&other).expect("user message must derive");
    let after_append = derive_app2api_session_id(&appended).expect("user message must derive");

    // Assert: 同内容两次调用相等（稳定 id，才能让 app2api 缓存分区命中）。
    assert_eq!(
        first, second,
        "derivation must be deterministic for identical bodies, got {first:?} then {second:?}"
    );
    // Assert: 换 user content 结果不同。
    assert_ne!(
        first, changed,
        "different user content must derive a different session id, got {first:?} twice"
    );
    // Assert: 多轮追加 assistant/tool/user 后，首条 user 消息不变 → 值不变。
    assert_eq!(
        first, after_append,
        "appending later turns must not change the derived id (anchor = first user message), \
         got {first:?} vs {after_append:?}"
    );
}

#[test]
fn b3_derive_returns_none_without_user_message() {
    // Arrange
    let no_messages = json!({"model": "gemini-2.5-flash", "stream": true});
    let no_user = json!({
        "messages": [
            {"role": "system", "content": "sys"},
            {"role": "assistant", "content": "prior answer"}
        ]
    });
    let blank_user = json!({"messages": [{"role": "user", "content": "   \n\t "}]});

    // Act + Assert
    assert!(
        derive_app2api_session_id(&no_messages).is_none(),
        "body without `messages` must derive nothing"
    );
    assert!(
        derive_app2api_session_id(&no_user).is_none(),
        "body without a `role==\"user\"` message must derive nothing"
    );
    assert!(
        derive_app2api_session_id(&blank_user).is_none(),
        "whitespace-only user content must derive nothing (trim → empty)"
    );
}

#[test]
fn b4_derive_array_content_matches_string_content() {
    // Arrange: 同一段文本，字符串形式与 partes 数组形式。
    let as_string = user_payload(json!("hello world"));
    let as_parts = json!({
        "messages": [{
            "role": "user",
            "content": [{"type": "text", "text": "hello world"}]
        }]
    });

    // Act
    let from_string = derive_app2api_session_id(&as_string).expect("string content must derive");
    let from_parts = derive_app2api_session_id(&as_parts).expect("parts content must derive");

    // Assert: 数组拼接 text 项后与字符串形式等价（契约 3）。
    assert_eq!(
        from_string, from_parts,
        "`[{{\"type\":\"text\",\"text\":\"hello world\"}}]` must derive the same id as \
         the string form, got {from_string:?} vs {from_parts:?}"
    );
}

// ---------------------------------------------------------------------------
// C. resolve_app2api_downstream_session
// ---------------------------------------------------------------------------

#[test]
fn c1_accepts_charset_clean_session_value() {
    // Arrange
    let headers = header_map(&[("x-session-id", "abc_DEF-123")]);

    // Act
    let resolved = resolve_app2api_downstream_session(&headers);

    // Assert
    assert_eq!(
        resolved.as_deref(),
        Some("abc_DEF-123"),
        "`^[A-Za-z0-9_-]{{1,128}}$` values must pass through unchanged"
    );
}

#[test]
fn c2_rejects_values_outside_charset_and_length() {
    // Arrange
    let with_space = header_map(&[("x-session-id", "bad value")]);
    let with_bang = header_map(&[("x-session-id", "bad!value")]);
    let too_long_value = "a".repeat(129);
    let too_long = header_map(&[("x-session-id", too_long_value.as_str())]);
    let max_len_value = "a".repeat(128);
    let max_len = header_map(&[("x-session-id", max_len_value.as_str())]);

    // Act + Assert
    assert!(
        resolve_app2api_downstream_session(&with_space).is_none(),
        "a value containing a space must be rejected, not forwarded"
    );
    assert!(
        resolve_app2api_downstream_session(&with_bang).is_none(),
        "a value containing `!` must be rejected, not forwarded"
    );
    assert!(
        resolve_app2api_downstream_session(&too_long).is_none(),
        "a 129-char value exceeds the 1..=128 budget and must be rejected"
    );
    assert_eq!(
        resolve_app2api_downstream_session(&max_len).as_deref(),
        Some(max_len_value.as_str()),
        "a 128-char value is the inclusive upper bound and must be accepted"
    );
}

#[test]
fn c3_priority_follows_session_header_priority() {
    // Arrange: 同时给出高优先级与低优先级会话头。
    let both = header_map(&[
        ("x-opencode-session", "high-priority"),
        ("x-session-id", "low-priority"),
    ]);
    let invalid_high = header_map(&[
        ("x-opencode-session", "has space"),
        ("x-session-id", "fallback-value"),
    ]);

    // Act
    let resolved_both = resolve_app2api_downstream_session(&both);
    let resolved_fallback = resolve_app2api_downstream_session(&invalid_high);

    // Assert
    assert_eq!(
        resolved_both.as_deref(),
        Some("high-priority"),
        "`x-opencode-session` outranks `x-session-id` in SESSION_HEADER_PRIORITY"
    );
    assert_eq!(
        resolved_fallback.as_deref(),
        Some("fallback-value"),
        "an invalid high-priority value must not shadow a valid lower-priority one"
    );
}

// ---------------------------------------------------------------------------
// D. loopback wire tests — x-session-id 真的被送到上游（或不该被送）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d1_wire_forwards_explicit_downstream_session_header() {
    // Arrange
    let (endpoint, captured) = spawn_header_mock().await;
    let executor = app2api_executor(&[("x-session-id", "abc")], true);
    let body = user_payload(json!("hello")); // 存在可派生内容，用于验证“显式优先”

    // Act
    let _resp = executor
        .execute_stream_request_with_timing_and_key(&endpoint, &body)
        .await
        .expect("app2api attempt must reach the mock (200 + SSE)");

    // Assert
    let captured = captured.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        1,
        "expected exactly 1 observed upstream attempt, got {}",
        captured.len()
    );
    assert_eq!(
        header_str(&captured[0], "x-session-id").as_deref(),
        Some("abc"),
        "explicit downstream `x-session-id` must be forwarded verbatim; observed headers: {:?}",
        observed(&captured[0])
    );
}

#[tokio::test]
async fn d2_wire_derives_session_from_first_user_message() {
    // Arrange
    let (endpoint, captured) = spawn_header_mock().await;
    let executor = app2api_executor(&[], true);
    let body = user_payload(json!("hello"));
    let expected = derive_app2api_session_id(&body)
        .expect("body carries a user message, derivation must succeed");

    // Act
    let _resp = executor
        .execute_stream_request_with_timing_and_key(&endpoint, &body)
        .await
        .expect("app2api attempt must reach the mock (200 + SSE)");

    // Assert
    let captured = captured.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        1,
        "expected exactly 1 observed upstream attempt, got {}",
        captured.len()
    );
    let sent = header_str(&captured[0], "x-session-id");
    assert_eq!(
        sent.as_deref(),
        Some(expected.as_str()),
        "without a downstream session header the derived id must be sent; \
         expected {expected:?}, observed headers: {:?}",
        observed(&captured[0])
    );
    assert!(
        is_derived_session_shape(&expected),
        "derived id shape drift: {expected:?}"
    );
}

#[tokio::test]
async fn d3_wire_sends_no_session_header_when_flag_disabled() {
    // Arrange: 默认 false —— 非 app2api 上游的 wire 头必须保持历史形态。
    let (endpoint, captured) = spawn_header_mock().await;
    let executor = app2api_executor(&[("x-session-id", "abc")], false);
    let body = user_payload(json!("hello"));

    // Act
    let _resp = executor
        .execute_stream_request_with_timing_and_key(&endpoint, &body)
        .await
        .expect("attempt must reach the mock (200 + SSE)");

    // Assert
    let captured = captured.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        1,
        "expected exactly 1 observed upstream attempt, got {}",
        captured.len()
    );
    let headers = &captured[0];
    assert!(
        header_str(headers, "x-session-id").is_none(),
        "with `with_gemini_app2api(false)` no `x-session-id` may reach the upstream; \
         observed headers: {:?}",
        observed(headers)
    );
    let names = observed(headers);
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("x-opencode-") && !n.starts_with("x-session-")),
        "disabled scope must stay free of opencode/session headers; observed headers: {names:?}"
    );
}

#[tokio::test]
async fn d4_wire_illegal_downstream_value_falls_back_to_derived_id() {
    // Arrange: 下游给了非法会话值（含空格与 `!`），不得原样透传。
    let (endpoint, captured) = spawn_header_mock().await;
    let executor = app2api_executor(&[("x-session-id", "bad value!")], true);
    let body = user_payload(json!("hello"));
    let expected = derive_app2api_session_id(&body)
        .expect("body carries a user message, derivation must succeed");

    // Act
    let _resp = executor
        .execute_stream_request_with_timing_and_key(&endpoint, &body)
        .await
        .expect("app2api attempt must reach the mock (200 + SSE)");

    // Assert
    let captured = captured.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        1,
        "expected exactly 1 observed upstream attempt, got {}",
        captured.len()
    );
    let sent = header_str(&captured[0], "x-session-id");
    assert_ne!(
        sent.as_deref(),
        Some("bad value!"),
        "an illegal downstream session value must never be forwarded verbatim"
    );
    assert_eq!(
        sent.as_deref(),
        Some(expected.as_str()),
        "an illegal downstream session value must fall back to the derived id; \
         expected {expected:?}, observed headers: {:?}",
        observed(&captured[0])
    );
    assert!(
        sent.as_deref() != Some("bad value!"),
        "regression guard: illegal value leaked on the wire"
    );
}
