use super::*;
    use crate::pool::KeyState;
use serde_json::json;

#[cfg(test)]
mod session_header_tests {
    use super::*;
    use crate::pool::{KeyPool, RoutingStrategy};

    fn downstream(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (k, v) in pairs {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn forbidden_exact_tos_signatures_isolate() {
        for body in [
            r#"{"error": {"code": 403, "message": "TERMS_OF_SERVICE_VIOLATION"}}"#,
            "Account suspended for violating Terms of Service",
            "CONSUMER_SUSPENDED",
        ] {
            let (kind, pool_err) = classify_forbidden(body, None);
            assert_eq!(kind, GatewayErrorKind::AuthInvalid, "body: {}", body);
            assert!(
                matches!(pool_err, PoolErrorType::PolicyViolation),
                "body: {}",
                body
            );
        }
    }

    #[test]
    fn forbidden_broad_substrings_do_not_isolate() {
        // Bare "violation"/"suspended" also match safety rejections and
        // other recoverable 403s: they must cool, never burn.
        for body in [
            "prompt violates policy for this request",
            "request suspended by content filter",
            "VIOLATION of usage policy detected in prompt",
        ] {
            let (kind, pool_err) = classify_forbidden(body, None);
            assert!(
                !matches!(
                    pool_err,
                    PoolErrorType::PolicyViolation | PoolErrorType::AuthInvalid { .. }
                ),
                "body: {}",
                body
            );
            assert_ne!(kind, GatewayErrorKind::AuthInvalid, "body: {}", body);
        }
    }

    #[test]
    fn forbidden_validation_required_isolates_for_human_verification() {
        // Exact shape from the reported failure: HTTP 403 VALIDATION_REQUIRED
        // is an account-level human-verification gate, not quota exhaustion.
        let body = r#"{"error": {"code": 403, "message": "Verify your account to continue.", "status": "PERMISSION_DENIED"}}"#;
        let (kind, pool_err) = classify_forbidden(body, None);
        assert_eq!(kind, GatewayErrorKind::AuthInvalid, "body: {}", body);
        assert!(
            matches!(pool_err, PoolErrorType::AccountValidationRequired),
            "body: {}",
            body
        );
        assert!(is_account_validation_required(body));
        // Pool-level effect: permanently isolated with a verification hint,
        // never a quota-window cooldown.
        let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        entry.record_failure(pool_err);
        assert_eq!(entry.current_state(), KeyState::Disabled);
        assert!(
            entry
                .disabled_reason()
                .unwrap_or_default()
                .contains("VALIDATION_REQUIRED"),
            "disabled reason must name the verification gate"
        );
    }

    #[test]
    fn forbidden_eligibility_freezes_for_days_and_keeps_pool_alive() {
        // Observed 2026-10-04 on Antigravity: chat completions for
        // gemini-3.8-flash-high returned this 403 body. It must freeze the
        // account for days (not a 60s blip that hammered the account every
        // minute) while leaving the rest of the pool schedulable.
        let body = r#"{
            "error": {
              "code": 403,
              "message": "Your current account is not eligible for Gemini Code Assist for individuals. To use Gemini Code Assist for individuals you must be 18 years old or older. If you think you are receiving this message in error, please ensure you have verified your age and try to log in again.",
              "status": "PERMISSION_DENIED"
            }
        }"#;
        assert!(
            is_account_eligibility_revoked(body),
            "body must be detected: {body}"
        );
        let (kind, pool_err) = classify_forbidden(body, None);
        assert_eq!(kind, GatewayErrorKind::AuthInvalid, "body: {body}");
        match &pool_err {
            PoolErrorType::AccountEligibility { reason } => {
                let reason = reason.as_deref().unwrap_or_default();
                assert!(
                    reason.contains("not eligible"),
                    "reason must carry the upstream message, got: {reason}"
                );
            }
            other => panic!("expected AccountEligibility freeze, got {other:?}"),
        }
        // Pool-level effect: days-long cooling (not disabled, not 60s), with
        // the eligibility reason exposed for the admin/web red badge.
        let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        entry.record_failure(pool_err);
        assert_eq!(entry.current_state(), KeyState::CoolingDown);
        assert_eq!(
            entry.cooldown_reason(),
            Some(crate::pool::entry::CooldownReason::Eligibility)
        );
        let remaining = entry.cooldown_remaining().expect("must still be cooling");
        assert!(
            remaining >= Duration::from_secs(3 * 24 * 60 * 60) - Duration::from_secs(60),
            "freeze must be ~3 days, got {remaining:?}"
        );
        assert!(
            entry
                .error_reason()
                .unwrap_or_default()
                .contains("not eligible"),
            "error_reason must expose the upstream message"
        );
    }

    #[test]
    fn probe_failure_classifies_403_eligibility_but_ignores_transport_blips() {
        // 探针路径与请求路径共用"确定性硬信号"分类：资格 403 → 给出长冷冻
        // 动作，由调用方 pool.record_error 落地（keepalive / 管理面刷新 / 拨测）。
        assert!(matches!(
            classify_probe_failure(
                403,
                "Your current account is not eligible for Gemini Code Assist for individuals."
            ),
            Some(PoolErrorType::AccountEligibility { .. })
        ));
        // 网络超时（status=0 / 5xx / 429）→ None：探针不得把瞬时抽风
        // 冻成账号问题（2026-10-04 的 quota_probe_failed 正是网络超时误伤）。
        assert!(classify_probe_failure(0, "").is_none());
        assert!(classify_probe_failure(503, "upstream oops").is_none());
        assert!(classify_probe_failure(429, "rate limit").is_none());
        // 软信号（quota 措辞）与 unknown-403 兜底 → None：探针只认确定性
        // 硬信号，绝不因 WAF/HTML/scope 类 403 给健康 key 套冷却。
        assert!(classify_probe_failure(403, "RESOURCE_EXHAUSTED #3501 quota exceeded").is_none());
        assert!(classify_probe_failure(403, "<html>Forbidden</html>").is_none());
        // 其它权威 403 签名同样被探针路径采纳，与请求路径一致。
        assert!(matches!(
            classify_probe_failure(403, "Verify your account to continue."),
            Some(PoolErrorType::AccountValidationRequired)
        ));
        assert!(matches!(
            classify_probe_failure(403, "ACCOUNT_SUSPENDED terms of service violation"),
            Some(PoolErrorType::PolicyViolation)
        ));
    }

    #[test]
    fn eligibility_403_with_validation_reason_still_freezes_not_isolates() {
        // Antigravity 同一"not eligible"条件有两种 body 形态（观测：
        // PERMISSION_DENIED；外部证据：VALIDATION_REQUIRED）。资格语义必须
        // 优先——冷冻 3 天可自愈，永久隔离不可逆（ADR 决策）。
        for body in [
            r#"{"error":{"code":403,"message":"Your current account is not eligible for Gemini Code Assist for individuals.","status":"VALIDATION_REQUIRED"}}"#,
            r#"{"error":{"code":403,"message":"Your current account is not eligible for Gemini Code Assist for individuals.","status":"PERMISSION_DENIED","reason":"RESTRICTED_AGE"}}"#,
        ] {
            let (kind, pool_err) = classify_forbidden(body, None);
            assert_eq!(kind, GatewayErrorKind::AuthInvalid, "body: {body}");
            assert!(
                matches!(pool_err, PoolErrorType::AccountEligibility { .. }),
                "eligibility must win over validation wording, got {pool_err:?} (body: {body})"
            );
            let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
            entry.record_failure(pool_err);
            assert_eq!(
                entry.current_state(),
                KeyState::CoolingDown,
                "eligibility freeze must NOT permanently isolate (body: {body})"
            );
        }
    }

    #[test]
    fn model_level_not_eligible_wording_must_not_freeze_whole_account() {
        // 无账号实体锚点的 "not eligible"（模型/项目级措辞）不得冻结整个
        // 账号 3 天——Antigravity 池按账号共享凭证，误冻会停摆其它可服务模型。
        for body in [
            "Your project is not eligible for gemini-2.5-pro",
            "Model gemini-2.5-pro is not eligible for this request",
            "not eligible for gemini code assist",
        ] {
            assert!(
                !is_account_eligibility_revoked(body),
                "model-level wording must NOT match account eligibility: {body}"
            );
            let (_, pool_err) = classify_forbidden(body, None);
            assert!(
                !matches!(pool_err, PoolErrorType::AccountEligibility { .. }),
                "must not freeze the account, got {pool_err:?} (body: {body})"
            );
        }
    }

    #[test]
    fn forbidden_quota_cools_instead_of_disabling() {
        let (kind, pool_err) = classify_forbidden("RESOURCE_EXHAUSTED #3501 quota exceeded", None);
        assert_eq!(kind, GatewayErrorKind::QuotaExhausted);
        match pool_err {
            PoolErrorType::QuotaExhausted { .. } => {}
            other => panic!("expected quota cooldown, got {:?}", other),
        }
        // Pool-level effect: cooling, not disabled.
        let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        entry.record_failure(pool_err);
        assert_eq!(entry.current_state(), KeyState::CoolingDown);
    }

    #[test]
    fn forbidden_unknown_body_cools_60s() {
        let (kind, pool_err) = classify_forbidden("some new google wording (403)", None);
        assert_eq!(kind, GatewayErrorKind::UpstreamUnavailable);
        match pool_err {
            PoolErrorType::RateLimit { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(60)));
            }
            other => panic!("expected 60s cooling, got {:?}", other),
        }
    }

    #[test]
    fn zen_free_tier_gate_403_is_quota_not_unknown_403() {
        // OpenCode zen `FreeTierError` (403): only the official client may use
        // `*-free` models. A proxied replay tripping this gate must cool as
        // quota (honest `quota_exhausted` + boundary guard) instead of cycling
        // the generic unknown-403 60s rate-limit cooldown forever.
        for body in [
            r#"{"type":"error","error":{"type":"FreeTierError","message":"OpenCode's free tier can only be used from within OpenCode"}}"#,
            r#"{"type":"error","error":{"type":"FreeTierError","message":"Error from provider (Console): OpenCode's free tier can only be used from within OpenCode"}}"#,
        ] {
            assert!(
                is_zen_free_tier_gate_body(body),
                "body must be detected: {body}"
            );
            let (kind, pool_err) = classify_forbidden(body, None);
            assert_eq!(kind, GatewayErrorKind::QuotaExhausted, "body: {body}");
            match pool_err {
                PoolErrorType::QuotaExhausted { retry_after } => {
                    assert_eq!(retry_after, Some(Duration::from_secs(900)));
                }
                other => panic!("expected quota cooldown, got {:?} (body: {body})", other),
            }
        }
        // Pool-level effect: cooling with Quota reason, never disabled.
        let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        let (_, pool_err) = classify_forbidden(
            r#"{"type":"error","error":{"type":"FreeTierError","message":"OpenCode's free tier can only be used from within OpenCode"}}"#,
            None,
        );
        entry.record_failure(pool_err);
        assert_eq!(entry.current_state(), KeyState::CoolingDown);
        assert_eq!(
            entry.cooldown_reason(),
            Some(crate::pool::entry::CooldownReason::Quota)
        );
    }

    #[test]
    fn zen_free_usage_limit_429_is_quota_not_rate_limit() {
        // Observed 2026-10-03 from the opencode zen proxy: the Console free
        // window closed and every zen key returned this body. The message says
        // "Rate limit exceeded", but the type `FreeUsageLimitError` means a
        // windowed usage quota — it must classify as QuotaExhausted so
        // `pool_quota_exhausted` reclassifies a fully-cooled pool to
        // `quota_exhausted` (clients see an honest quota signal instead of a
        // misleading gateway-side `rate_limit_exceeded`).
        for body in [
            r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Rate limit exceeded. Please try again later."},"metadata":{}}"#,
            r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Error from provider (Console): Rate limit exceeded. Please try again later."}}"#,
        ] {
            assert!(
                is_zen_free_usage_limit_body(body),
                "body must be detected: {body}"
            );
            let (kind, pool_err) = classify_too_many_requests(body, None);
            assert_eq!(kind, GatewayErrorKind::QuotaExhausted, "body: {body}");
            assert!(
                matches!(pool_err, PoolErrorType::QuotaExhausted { .. }),
                "got {:?} (body: {body})",
                pool_err
            );
        }
        // Pool-level effect: Quota cooldown reason (feeds `any_key_quota_cooldown`).
        let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        let (_, pool_err) = classify_too_many_requests(
            r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"Rate limit exceeded. Please try again later."},"metadata":{}}"#,
            None,
        );
        entry.record_failure(pool_err);
        assert_eq!(entry.current_state(), KeyState::CoolingDown);
        assert_eq!(
            entry.cooldown_reason(),
            Some(crate::pool::entry::CooldownReason::Quota)
        );
    }

    #[test]
    fn forbidden_sense_rate_limit_signal_beats_quota_wording() {
        // Sense/商汤 labels RPM rejections `type: "quota_exceeded_error"` even
        // on 403 (same mislabel as the 429 path): the rate-limit signal must
        // win, otherwise the key is cooled for ~15 minutes and failover is
        // shut down for a self-recovering window.
        for body in [
            r#"{"error":{"message":"rpm exhausted","type":"quota_exceeded_error","code":"8"}}"#,
            r#"{"error":{"message":"inference exceeds tpm/rpm limit","type":"quota_exceeded_error","code":"8"}}"#,
            r#"{"error":{"message":"requests per minute exceeded","type":"quota_exceeded_error"}}"#,
        ] {
            let (kind, pool_err) = classify_forbidden(body, None);
            assert!(
                matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
                "403 Sense rate-limit body must stay RateLimitExceeded, got {:?} (body: {body})",
                kind
            );
            assert!(
                matches!(pool_err, PoolErrorType::RateLimit { .. }),
                "got {:?} (body: {body})",
                pool_err
            );
        }
    }

    #[test]
    fn forbidden_balance_wording_is_terminal_quota() {
        // Billing wording on a 403 is account-balance exhaustion, not a
        // transient window: classify as quota (never a 60s rate-limit blip).
        for body in [
            r#"{"error":{"message":"insufficient balance","type":"insufficient_balance"}}"#,
            "your account balance is exhausted",
            r#"{"error":{"message":"out of credits","type":"billing_error"}}"#,
        ] {
            let (kind, pool_err) = classify_forbidden(body, None);
            assert_eq!(kind, GatewayErrorKind::QuotaExhausted, "body: {body}");
            assert!(
                matches!(pool_err, PoolErrorType::QuotaExhausted { .. }),
                "got {:?} (body: {body})",
                pool_err
            );
        }
    }

    #[test]
    fn quota_429_body_cools_for_advertised_reset() {
        // Exact shape observed from cloudcode-pa (Antigravity): HTTP 429,
        // RESOURCE_EXHAUSTED / QUOTA_EXHAUSTED, reset embedded in the message.
        let body = r#"{
          "error": {
            "code": 429,
            "message": "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 15h21m26s.",
            "status": "RESOURCE_EXHAUSTED",
            "details": [
              {
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "QUOTA_EXHAUSTED",
                "domain": "cloudcode-pa.googleapis.com",
                "metadata": {"uiMessage": "true", "model": "gemini-3.8-flash-high"}
              }
            ]
          }
        }"#;
        let expected = Duration::from_secs(15 * 3600 + 21 * 60 + 26);
        assert_eq!(parse_reset_duration(body), Some(expected));

        let (kind, pool_err) = classify_too_many_requests(body, None);
        assert_eq!(kind, GatewayErrorKind::QuotaExhausted);
        match pool_err {
            PoolErrorType::QuotaExhausted { retry_after } => {
                assert_eq!(retry_after, Some(expected));
            }
            other => panic!("expected quota cooldown, got {:?}", other),
        }
    }

    #[test]
    fn quota_reset_prefers_body_over_shorter_header() {
        // Without an explicit reset the pool falls back to its conservative
        // default; with one, the advertised window must win over Retry-After.
        let (kind, pool_err) = classify_too_many_requests("QUOTA_EXHAUSTED", None);
        assert_eq!(kind, GatewayErrorKind::QuotaExhausted);
        match pool_err {
            PoolErrorType::QuotaExhausted { retry_after } => assert_eq!(retry_after, None),
            other => panic!("expected quota cooldown, got {:?}", other),
        }

        let body = "Individual quota reached. Resets in 2h0m0s.";
        match classify_too_many_requests(body, Some(Duration::from_secs(60))).1 {
            PoolErrorType::QuotaExhausted { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(7200)));
            }
            other => panic!("expected quota cooldown, got {:?}", other),
        }
    }

    #[test]
    fn plain_429_stays_rate_limit_not_quota() {
        let header = Some(Duration::from_secs(5));
        let (kind, pool_err) =
            classify_too_many_requests(r#"{"error": {"message": "Rate limit exceeded"}}"#, header);
        assert_eq!(
            kind,
            GatewayErrorKind::RateLimitExceeded {
                retry_after: header
            }
        );
        assert!(matches!(pool_err, PoolErrorType::RateLimit { .. }));

        // Per-minute TPM quota wording is a transient rate limit, not a
        // windowed account quota: keep the short path.
        let (kind, pool_err) = classify_too_many_requests(
            r#"{"error": {"message": "TPM quota exceeded"}}"#,
            Some(Duration::from_secs(10)),
        );
        assert!(
            matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
            "got {:?}",
            kind
        );
        assert!(matches!(pool_err, PoolErrorType::RateLimit { .. }));

        // Sense (商汤) returns `type: "quota_exceeded_error"` even when only RPM is exhausted.
        // It must be classified as a RateLimitExceeded, allowing pool failover / retry,
        // rather than shutting down the key as QuotaExhausted.
        let sense_rpm_body =
            r#"{"error":{"message":"rpm exhausted","type":"quota_exceeded_error","code":"8"}}"#;
        let (kind, pool_err) = classify_too_many_requests(sense_rpm_body, None);
        assert!(
            matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
            "Sense RPM error must be classified as RateLimitExceeded, got {:?}",
            kind
        );
        assert!(matches!(pool_err, PoolErrorType::RateLimit { .. }));

        let sense_tpm_body = r#"{"error":{"message":"inference exceeds tpm/rpm limit","type":"rate_limit_error","code":"429003"}}"#;
        let (kind, pool_err) = classify_too_many_requests(sense_tpm_body, None);
        assert!(
            matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
            "Sense TPM/RPM error must be classified as RateLimitExceeded, got {:?}",
            kind
        );
        assert!(matches!(pool_err, PoolErrorType::RateLimit { .. }));
    }

    #[test]
    fn gemini_quota_bodies_are_detected() {
        // Native Gemini Developer API 429 shapes: the protobuf status enum
        // (underscore form) and the prose message both identify a closed
        // quota window, not a transient per-second rate limit.
        for body in [
            r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details.","status":"RESOURCE_EXHAUSTED"}}"#,
            r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#,
            r#"{"error":{"code":429,"message":"resource_exhausted: daily limit reached","status":"RESOURCE_EXHAUSTED"}}"#,
            r#"{"error":{"code":429,"message":"RESOURCE_EXHAUSTED"}}"#,
        ] {
            assert!(is_gemini_quota_body(body), "body must be detected: {body}");
            let (kind, pool_err) = classify_too_many_requests(body, None);
            assert_eq!(kind, GatewayErrorKind::QuotaExhausted, "body: {body}");
            assert!(
                matches!(pool_err, PoolErrorType::QuotaExhausted { .. }),
                "got {:?} (body: {body})",
                pool_err
            );
        }
    }

    #[test]
    fn gemini_quota_does_not_swallow_plain_rate_limits() {
        // Anti-misclassification: a generic per-minute rate limit (even when it
        // says "quota exceeded") must keep the short RateLimit path, otherwise
        // a self-recovering window shuts down failover. Sense/商汤 mislabels an
        // RPM rejection `quota_exceeded_error`, so the rate-limit signal guard
        // matters here too.
        for body in [
            r#"{"error": {"message": "Rate limit exceeded"}}"#,
            r#"{"error": {"message": "TPM quota exceeded"}}"#,
            r#"{"error":{"message":"rpm exhausted","type":"quota_exceeded_error","code":"8"}}"#,
            r#"{"error":{"message":"requests per minute exceeded","type":"quota_exceeded_error"}}"#,
            // Gemini's *per-minute* quota 429 is a transient rate limit, not a
            // closed window: the rate-limit signal guard keeps the short path
            // so the key recovers on its own instead of cooling for a window.
            r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Generate Content API requests per minute' and limit 'GenerateContent request limit per minute for a region'","status":"RESOURCE_EXHAUSTED"}}"#,
            // The generic token "quota exceeded" alone (no Gemini-specific
            // RESOURCE_EXHAUSTED / "exceeded your current quota") must not
            // enter the new Gemini long-cooldown branch: other upstreams use
            // that wording for their own legacy quota path.
            r#"{"error":{"message":"quota exceeded"}}"#,
        ] {
            assert!(
                !is_gemini_quota_body(body),
                "body must NOT be read as Gemini quota: {body}"
            );
            let (kind, pool_err) = classify_too_many_requests(body, None);
            assert!(
                matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
                "expected RateLimitExceeded, got {:?} (body: {body})",
                kind
            );
            assert!(
                matches!(pool_err, PoolErrorType::RateLimit { .. }),
                "got {:?} (body: {body})",
                pool_err
            );
        }
    }

    #[test]
    fn gemini_retry_delay_is_parsed() {
        // protobuf duration shapes Gemini emits in `RetryInfo.retryDelay`.
        assert_eq!(
            parse_gemini_retry_delay(r#"{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"12s"}]}"#),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            parse_gemini_retry_delay(r#"{"retry_delay": "45s"}"#),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            parse_gemini_retry_delay(r#"{"retryDelay": "0.5s"}"#),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            parse_gemini_retry_delay(r#"{"retryDelay":"250ms"}"#),
            Some(Duration::from_millis(250))
        );
        // Unparseable / absent / zero hints must not fabricate a cooldown.
        for body in [
            r#"{"error":{"message":"resource exhausted"}}"#,
            r#"{"retryDelay":"abc"}"#,
            r#"{"retryDelay":"12"}"#,
            r#"{"retryDelay":"0s"}"#,
        ] {
            assert_eq!(
                parse_gemini_retry_delay(body),
                None,
                "body must not yield a delay: {body}"
            );
        }
    }

    #[test]
    fn gemini_quota_429_cools_for_retry_delay() {
        // End to end: a native Gemini quota 429 without any `Resets in ...`
        // hint cools for `RetryInfo.retryDelay` instead of the 3s rate-limit
        // blip.
        let body = r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"12s"}]}}"#;
        let (kind, pool_err) = classify_too_many_requests(body, None);
        assert_eq!(kind, GatewayErrorKind::QuotaExhausted);
        match pool_err {
            PoolErrorType::QuotaExhausted { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(12)));
            }
            other => panic!("expected quota cooldown, got {:?}", other),
        }

        // The body `Resets in ...` hint and the Retry-After header both keep
        // precedence over retryDelay.
        let with_reset = r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"quota exceeded. Resets in 1h0m0s. retryDelay":"99s"}}"#;
        match classify_too_many_requests(with_reset, Some(Duration::from_secs(30))).1 {
            PoolErrorType::QuotaExhausted { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(3600)));
            }
            other => panic!("expected quota cooldown, got {:?}", other),
        }
        let header_body = r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"quota exhausted","retryDelay":"99s"}}"#;
        match classify_too_many_requests(header_body, Some(Duration::from_secs(30))).1 {
            PoolErrorType::QuotaExhausted { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(30)));
            }
            other => panic!("expected quota cooldown, got {:?}", other),
        }

        // Pool-level effect: cooling with the Quota reason (feeds the quota
        // boundary guard), never disabled.
        let entry = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        entry.record_failure(PoolErrorType::QuotaExhausted {
            retry_after: Some(Duration::from_secs(12)),
        });
        assert_eq!(entry.current_state(), KeyState::CoolingDown);
        assert_eq!(
            entry.cooldown_reason(),
            Some(crate::pool::entry::CooldownReason::Quota)
        );
    }

    #[test]
    fn rate_limit_signal_wins_over_quota_wording() {
        // A mixed body that carries both a transient rate-limit signal and
        // quota wording must keep the rate-limit path: the rate-limit signal
        // is the actionable, recoverable interpretation (anti-hammering),
        // whereas shutting the key down would block failover.
        let mixed = r#"{"error":{"message":"quota_exhausted but rpm reached","type":"quota_exceeded_error","code":"8"}}"#;
        let (kind, pool_err) = classify_too_many_requests(mixed, None);
        assert!(
            matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
            "mixed quota+rpm body must classify as RateLimitExceeded, got {:?}",
            kind
        );
        assert!(matches!(pool_err, PoolErrorType::RateLimit { .. }));
    }

    #[test]
    fn identifier_like_rpm_user_stays_genuine_quota() {
        // `_` is kept inside tokens, so an identifier such as `rpm_user` must
        // NOT be read as an `rpm` rate-limit signal: a genuine account quota
        // message mentioning such an identifier stays on the quota path.
        let genuine = r#"{"error":{"message":"quota_exhausted for account rpm_user","type":"insufficient_balance","code":"402"}}"#;
        assert!(
            is_quota_exhausted_body(genuine),
            "identifier `rpm_user` must not suppress a genuine quota signal"
        );
    }

    #[test]
    fn qps_and_concurrency_bodies_stay_rate_limit() {
        let qps = r#"{"error":{"message":"qps exceeded","type":"rate_limit_error"}}"#;
        assert!(
            !is_quota_exhausted_body(qps),
            "qps body must be a rate limit"
        );

        let concurrency =
            r#"{"error":{"message":"concurrency limit reached","type":"rate_limit_error"}}"#;
        assert!(
            !is_quota_exhausted_body(concurrency),
            "concurrency body must be a rate limit"
        );

        let spaced = r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#;
        assert!(
            !is_quota_exhausted_body(spaced),
            "space-variant `rate limit` must be a rate limit"
        );
    }

    #[test]
    fn huge_malformed_body_never_panics_and_stays_bounded() {
        // The call site truncates upstream bodies to 64 KiB, but the matcher
        // must still behave on arbitrarily long / malformed input without
        // panicking or blowing up (defense in depth for hostile upstreams).
        let mut huge = String::with_capacity(1 << 20);
        huge.push_str("{\"error\":{\"message\":\"");
        for _ in 0..((1 << 20) - 128) {
            huge.push('x');
        }
        huge.push_str("rpm exhausted");
        huge.push_str("\"}}");
        assert!(
            !is_quota_exhausted_body(&huge),
            "huge body ending in rpm signal must be a rate limit"
        );

        let mut huge_quota = String::with_capacity(1 << 20);
        huge_quota.push_str("{\"error\":{\"message\":\"");
        for _ in 0..((1 << 20) - 128) {
            huge_quota.push('x');
        }
        huge_quota.push_str("QUOTA_EXHAUSTED resets in 15h");
        huge_quota.push_str("\"}}");
        assert!(
            is_quota_exhausted_body(&huge_quota),
            "huge body ending in explicit QUOTA_EXHAUSTED must stay quota"
        );
    }

    #[test]
    fn quota_wording_with_long_reset_counts_as_quota() {
        // No QUOTA_EXHAUSTED reason code, but a 15m+ advertised window: still a
        // windowed quota and must not be knocked every few seconds.
        let (kind, pool_err) =
            classify_too_many_requests("Quota reached for this account. Resets in 15m0s.", None);
        assert_eq!(kind, GatewayErrorKind::QuotaExhausted);
        match pool_err {
            PoolErrorType::QuotaExhausted { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(900)));
            }
            other => panic!("expected quota cooldown, got {:?}", other),
        }

        // Short window stays on the exact-duration rate-limit path.
        let (kind, _) =
            classify_too_many_requests("Quota reached for this account. Resets in 4m0s.", None);
        assert!(
            matches!(kind, GatewayErrorKind::RateLimitExceeded { .. }),
            "got {:?}",
            kind
        );
    }

    #[test]
    fn parse_reset_duration_accepts_compact_groups_and_rejects_noise() {
        assert_eq!(
            parse_reset_duration("Resets in 2d3h4m5s."),
            Some(Duration::from_secs(2 * 86400 + 3 * 3600 + 4 * 60 + 5))
        );
        assert_eq!(
            parse_reset_duration("resets in 30m"),
            Some(Duration::from_secs(1800))
        );
        assert_eq!(parse_reset_duration("no hint here"), None);
        assert_eq!(parse_reset_duration("Resets in soon"), None);
        // A bare number without a unit is not a duration.
        assert_eq!(parse_reset_duration("Resets in 5 requests"), None);
        // A garbled later group invalidates the whole hint rather than
        // yielding the valid prefix.
        assert_eq!(
            parse_reset_duration("Resets in 1h999999999999999999999999s"),
            None
        );
    }

    #[test]
    fn prefers_opencode_session_over_aliases() {
        // Must conform to ^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$ (12 hex + 14 base62).
        let valid_ses = "ses_0123456789abcdef01234567AB";
        let valid_aff = "ses_0123456789abcdef01234567CD";
        let headers = downstream(&[
            ("x-session-affinity", valid_aff),
            ("x-opencode-session", valid_ses),
        ]);
        assert_eq!(resolve_upstream_session(&headers), valid_ses);
    }

    #[test]
    fn falls_back_through_alias_priority() {
        let valid_sid = "ses_0123456789abcdef01234567EF";
        let headers = downstream(&[("x-session-id", valid_sid)]);
        assert_eq!(resolve_upstream_session(&headers), valid_sid);
        let valid_pony = "ses_0123456789abcdef01234567GH";
        let headers = downstream(&[("x-pony-session", valid_pony)]);
        assert_eq!(resolve_upstream_session(&headers), valid_pony);
    }

    #[test]
    fn generates_prefixed_id_when_missing_or_blank() {
        let empty = HeaderMap::new();
        let generated = resolve_upstream_session(&empty);
        assert!(generated.starts_with("ses_"), "got {}", generated);
        // Generated fallbacks must satisfy the session contract shape too.
        assert!(
            is_valid_zen_session_format(&generated),
            "generated id must match ^ses_[0-9a-f]{{12}}[0-9A-Za-z]{{14}}$, got {}",
            generated
        );
        let blank = downstream(&[("x-opencode-session", "   ")]);
        assert!(resolve_upstream_session(&blank).starts_with("ses_"));
        assert_ne!(
            resolve_upstream_session(&empty),
            resolve_upstream_session(&empty)
        );
    }

    #[test]
    fn legacy_long_session_is_rejected_and_replaced() {
        // The v1 68-char shape (`ses_` + 64 lowercase hex) was a misreading of
        // the binary; empirically it is rejected by the upstream gate (403).
        // Downstream values in that shape must be discarded.
        let legacy = "ses_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(!is_valid_zen_session_format(legacy));
        let headers = downstream(&[("x-opencode-session", legacy)]);
        let resolved = resolve_upstream_session(&headers);
        assert_ne!(resolved, legacy);
        assert!(is_valid_zen_session_format(&resolved), "got {}", resolved);
    }

    #[test]
    fn non_hex_prefix_session_is_rejected_and_replaced() {
        // 26 alphanumeric chars is NOT enough: the gate requires 12 lowercase
        // hex first. Both shapes below were observed returning HTTP 403
        // FreeTierError while `12 hex + 14 base62` returned 200 (same payload).
        let prefixed_ok = "ses_4c09de94431dAAAAAAAAAAAAAA";
        assert!(is_valid_zen_session_format(prefixed_ok));
        for rejected in [
            "ses_GQs9Ss1p7NsR7NoY1p7hRVA5sV",
            "ses_f5UiF7wZNEXb7qX7ffel4GaRb2",
            "ses_PziUUHVrMVc4TPCkQnvULUGYLk",
        ] {
            assert!(
                !is_valid_zen_session_format(rejected),
                "26-char all-base62 session with a non-hex prefix must be rejected, got {}",
                rejected
            );
            let headers = downstream(&[("x-opencode-session", rejected)]);
            let resolved = resolve_upstream_session(&headers);
            assert_ne!(
                resolved, rejected,
                "non-hex-prefix downstream session must be discarded and regenerated"
            );
            assert!(
                is_valid_zen_session_format(&resolved),
                "regenerated session must satisfy ^ses_[0-9a-f]{{12}}[0-9A-Za-z]{{14}}$, got {}",
                resolved
            );
        }
    }

    #[test]
    fn zen_scope_gating() {
        // Direct zen base.
        assert!(is_opencode_zen_target(
            "opencode-official",
            "https://opencode.ai/zen/v1/responses"
        ));
        // Forward-proxy zen base under a non-opencode provider name.
        assert!(is_opencode_zen_target(
            "pony-proxy",
            "https://access.ponyjob.top/pony_abc/opencode/zen/v1/responses"
        ));
        // Go endpoints opt out even for opencode providers.
        assert!(!is_opencode_zen_target(
            "opencode-go",
            "https://opencode.ai/zen/go/v1/responses"
        ));
        // Unrelated upstreams never match.
        assert!(!is_opencode_zen_target(
            "sense",
            "https://token.sensenova.cn/v1/chat/completions"
        ));
        assert!(!is_opencode_zen_target("bai", "https://example.com/v1"));
        // Matching is case-insensitive.
        assert!(is_opencode_zen_target(
            "OpenCode-Zen",
            "https://opencode.ai/ZEN/v1/responses"
        ));
    }

    #[test]
    fn build_headers_carries_session_and_own_ua_for_zen() {
        let pool = Arc::new(KeyPool::new("test", RoutingStrategy::RoundRobin));
        let key = ApiKeyEntry::new("k1", "sk-test", 1, 10);
        // Session shape: ses_ + 12 lowercase hex + 14 base62 (30 total).
        let valid_ses = "ses_0123456789abcdef01234567IJ";
        let executor = UpstreamExecutor::new(pool, 1)
            .with_downstream_headers(&downstream(&[("x-opencode-session", valid_ses)]))
            .with_opencode_zen(true);
        let headers = futures::executor::block_on(executor.build_headers(&key, None)).unwrap();
        assert_eq!(headers.get("x-opencode-session").unwrap(), valid_ses);
        assert_eq!(headers.get("x-opencode-session-id").unwrap(), valid_ses);
        assert_eq!(headers.get("x-session-affinity").unwrap(), valid_ses);
        assert_eq!(headers.get("x-session-id").unwrap(), valid_ses);
        // `X-Session-Id` normalizes onto `x-session-id`, so reading either
        // casing must yield the same session value.
        assert_eq!(headers.get("X-Session-Id").unwrap(), valid_ses);
        assert_eq!(headers.get("x-opencode-client").unwrap(), "ponyllm");
        // CONTRACT-v1 C2: process-stable project id, `prj_` + 32 lowercase hex.
        let project = headers
            .get("x-opencode-project")
            .expect("zen headers must carry x-opencode-project")
            .to_str()
            .unwrap();
        let project_suffix = project.strip_prefix("prj_").unwrap_or_else(|| {
            panic!("x-opencode-project must start with `prj_`, got {project:?}")
        });
        assert_eq!(project_suffix.len(), 32, "got {project:?}");
        assert!(
            project_suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
            "project id suffix must be lowercase hex, got {project:?}"
        );
        // CONTRACT-v1 C2: per-attempt request id, `req_` + 32 lowercase hex.
        let request_id = headers
            .get("x-opencode-request-id")
            .expect("zen headers must carry x-opencode-request-id")
            .to_str()
            .unwrap();
        let request_suffix = request_id.strip_prefix("req_").unwrap_or_else(|| {
            panic!("x-opencode-request-id must start with `req_`, got {request_id:?}")
        });
        assert_eq!(request_suffix.len(), 32, "got {request_id:?}");
        assert!(
            request_suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
            "request id suffix must be lowercase hex, got {request_id:?}"
        );
        assert_eq!(
            headers.get(USER_AGENT).unwrap().to_str().unwrap(),
            "opencode/1.18.35 (Linux; x64)"
        );

        // A second attempt (fresh `build_headers` call) keeps the same session
        // and project id but must mint a different request id; the project id
        // is process-stable for the whole process.
        let headers2 = futures::executor::block_on(executor.build_headers(&key, None)).unwrap();
        assert_eq!(
            headers2.get("x-opencode-project").unwrap(),
            headers.get("x-opencode-project").unwrap()
        );
        assert_ne!(
            headers2.get("x-opencode-request-id").unwrap(),
            headers.get("x-opencode-request-id").unwrap(),
            "each upstream attempt must carry a distinct x-opencode-request-id"
        );
        assert_eq!(
            headers2.get("x-opencode-session").unwrap(),
            headers.get("x-opencode-session").unwrap()
        );

        let pool = Arc::new(KeyPool::new("test", RoutingStrategy::RoundRobin));
        let fallback = UpstreamExecutor::new(pool, 1).with_opencode_zen(true);
        let headers = futures::executor::block_on(fallback.build_headers(&key, None)).unwrap();
        let session = headers.get("x-opencode-session").unwrap().to_str().unwrap();
        assert!(
            is_valid_zen_session_format(session),
            "generated fallback session must match ^ses_[0-9a-f]{{12}}[0-9A-Za-z]{{14}}$, got {}",
            session
        );
        assert!(session.starts_with("ses_"), "got {}", session);
    }

    #[test]
    fn build_headers_untouched_outside_zen_scope() {
        let pool = Arc::new(KeyPool::new("test", RoutingStrategy::RoundRobin));
        let key = ApiKeyEntry::new("k1", "sk-test", 1, 10);
        // Default executor: no session headers at all (historical wire shape).
        let plain = UpstreamExecutor::new(pool, 1)
            .with_downstream_headers(&downstream(&[("x-opencode-session", "ses-keep")]));
        let headers = futures::executor::block_on(plain.build_headers(&key, None)).unwrap();
        assert!(headers.get("x-opencode-session").is_none());
        assert!(headers.get("x-opencode-session-id").is_none());
        assert!(headers.get("x-session-affinity").is_none());
        assert!(headers.get("x-session-id").is_none());
        assert!(headers.get("X-Session-Id").is_none());
        assert!(headers.get("x-opencode-client").is_none());
        assert!(headers.get("x-opencode-project").is_none());
        assert!(headers.get("x-opencode-request-id").is_none());
        // Zero `x-opencode-*` / `x-session-*` headers of any spelling.
        assert!(
            headers.keys().all(|name| {
                let n = name.as_str();
                !n.starts_with("x-opencode-") && !n.starts_with("x-session-")
            }),
            "non-zen wire must stay free of opencode/session headers, got {:?}",
            headers.keys().collect::<Vec<_>>()
        );
        assert_eq!(headers.get(USER_AGENT).map(|v| v.to_str().unwrap()), None);
        // Auth headers still present.
        assert!(headers.get(AUTHORIZATION).is_some());
        assert!(headers.get("x-api-key").is_some());
    }

    #[test]
    fn test_antigravity_headers_and_envelope_request_id_unified() {
        let pool = Arc::new(KeyPool::new("antigravity", RoutingStrategy::RoundRobin));
        let cred = crate::pool::AntigravityCredential {
            access_token: Some("fake-token-123".to_string()),
            refresh_token: "1//fake-refresh".to_string(),
            client_id: "fake-client".to_string(),
            client_secret: "fake-secret".to_string(),
            project_id: "test-proj".to_string(),
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let tm = Arc::new(crate::pool::AntigravityTokenManager::new(
            "ag-key-1",
            cred,
            reqwest::Client::new(),
        ));
        let key = ApiKeyEntry::new_antigravity("ag-key-1", tm, 1, 10);

        let executor = UpstreamExecutor::new(pool, 1);
        let expected_req_id = "agent/uuid-1/1700000000/traj-1/1";
        let body = serde_json::json!({
            "requestId": expected_req_id,
            "project": "test-proj"
        });
        let headers =
            futures::executor::block_on(executor.build_headers(&key, Some(&body))).unwrap();

        assert_eq!(headers.get("requestId").unwrap(), expected_req_id);
        assert_eq!(headers.get("requestType").unwrap(), "agent");
        assert_eq!(
            headers.get("x-goog-api-client").unwrap(),
            "gl-node/22.14.0 gdcl/1.1.24"
        );
        assert_eq!(
            headers.get(USER_AGENT).unwrap(),
            crate::pool::ANTIGRAVITY_USER_AGENT
        );
        assert!(headers.get(reqwest::header::ACCEPT).is_some());
    }

    #[test]
    fn test_failover_rewrites_antigravity_project_id_for_selected_key() {
        let cred = crate::pool::AntigravityCredential {
            access_token: Some("fake-tok".to_string()),
            refresh_token: "1//rf".to_string(),
            client_id: "id".to_string(),
            client_secret: "sec".to_string(),
            project_id: "project-of-key-2".to_string(),
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let tm = Arc::new(crate::pool::AntigravityTokenManager::new(
            "ag-k2",
            cred,
            reqwest::Client::new(),
        ));
        let key2 = ApiKeyEntry::new_antigravity("ag-k2", tm, 1, 10);

        let pre_serialized_body = serde_json::json!({
            "project": "project-of-key-1",
            "requestId": "agent/u/1/t/1"
        });

        let prepared = UpstreamExecutor::prepare_effective_body(&key2, &pre_serialized_body);
        assert_eq!(prepared["project"], "project-of-key-2");
        assert_eq!(prepared["requestId"], "agent/u/1/t/1");
    }

    #[test]
    fn prepare_effective_body_rewrites_non_string_request_id() {
        let cred = crate::pool::AntigravityCredential {
            access_token: Some("fake-tok".to_string()),
            refresh_token: "1//rf".to_string(),
            client_id: "id".to_string(),
            client_secret: "sec".to_string(),
            project_id: "proj".to_string(),
            expiry: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        };
        let tm = Arc::new(crate::pool::AntigravityTokenManager::new(
            "ag-k3",
            cred,
            reqwest::Client::new(),
        ));
        let key = ApiKeyEntry::new_antigravity("ag-k3", tm, 1, 10);

        // Non-string ids are never usable: the body (and therefore the header,
        // which reads the body) must carry the generated gateway id.
        for hostile in [json!(12345), Value::Null, json!(true), json!([1, 2, 3])] {
            let body = json!({ "project": "proj", "requestId": hostile });
            let prepared = UpstreamExecutor::prepare_effective_body(&key, &body);
            let id = prepared["requestId"]
                .as_str()
                .expect("non-string requestId must be replaced by a string id");
            assert!(
                id.starts_with("agent/") && id.contains("/traj-default/"),
                "unexpected generated id: {id}"
            );
        }

        // A legal string id is preserved verbatim.
        let body = json!({ "project": "proj", "requestId": "agent/u/9/traj-x/2" });
        let prepared = UpstreamExecutor::prepare_effective_body(&key, &body);
        assert_eq!(prepared["requestId"], "agent/u/9/traj-x/2");
    }
}

#[cfg(test)]
mod pool_wait_tests {
    use super::*;
    use crate::pool::{KeyPool, RateLimits, RoutingStrategy};

    #[test]
    fn extract_response_tokens_across_wire_shapes() {
        // OpenAI chat / responses: usage.total_tokens wins.
        assert_eq!(
            extract_response_tokens(
                &json!({"usage": {"prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12}})
            ),
            12
        );
        // Anthropic messages: input + output.
        assert_eq!(
            extract_response_tokens(&json!({"usage": {"input_tokens": 3, "output_tokens": 4}})),
            7
        );
        // prompt/completion split without total.
        assert_eq!(
            extract_response_tokens(
                &json!({"usage": {"prompt_tokens": 10, "completion_tokens": 20}})
            ),
            30
        );
        // Missing/absent usage -> 0 (request-only accounting).
        assert_eq!(extract_response_tokens(&json!({"choices": []})), 0);
        assert_eq!(extract_response_tokens(&json!({"usage": {}})), 0);
    }

    #[test]
    fn attempt_meter_guard_counts_request_at_admission() {
        let pool = KeyPool::new("p", RoutingStrategy::RoundRobin);
        pool.add_key(ApiKeyEntry::new("k1", "t", 1, 10));
        let keys = pool.snapshot_keys();
        let meter = keys[0].meter();
        {
            // Admission counts the request into the window immediately (RPM
            // slot visible to the next select — no admission-to-settlement
            // TOCTOU) and takes the in-flight slot.
            let mut guard = AttemptMeterGuard::admit(meter);
            assert_eq!(meter.requests_in_window(), 1);
            assert_eq!(meter.in_flight(), 1);
            guard.tokens = 100;
        }
        // Drop: in-flight released; tokens settled (token-only, no extra
        // request) when > 0.
        assert_eq!(meter.in_flight(), 0);
        assert_eq!(meter.tokens_in_window(), 100);
        assert_eq!(meter.requests_in_window(), 1);
    }

    #[test]
    fn attempt_meter_guard_skips_tokens_when_zero() {
        let pool = KeyPool::new("p", RoutingStrategy::RoundRobin);
        pool.add_key(ApiKeyEntry::new("k1", "t", 1, 10));
        let keys = pool.snapshot_keys();
        let meter = keys[0].meter();
        {
            // Stream path: tokens stays 0 (no usage at this layer) — the drop
            // still releases the in-flight slot but settles no tokens.
            let _guard = AttemptMeterGuard::admit(meter);
            assert_eq!(meter.requests_in_window(), 1);
            assert_eq!(meter.in_flight(), 1);
        }
        assert_eq!(meter.in_flight(), 0);
        assert_eq!(meter.tokens_in_window(), 0);
        assert_eq!(meter.requests_in_window(), 1);
    }

    #[test]
    fn balance_wording_bodies_are_fail_fast_signals() {
        // Billing language anywhere in the body marks balance exhaustion;
        // window language alone must NOT.
        for body in [
            "Insufficient balance. Please top up.",
            r#"{"error":{"message":"your account credit is exhausted","code":"402"}}"#,
            "Budget exceeded for this project",
            "Payment required to continue using the API",
            "402 payment required",
        ] {
            assert!(is_balance_exhausted_body(body), "body: {body}");
        }
        for body in [
            "TPM quota exceeded",
            "Individual quota reached. Resets in 15h21m26s.",
            "rpm exhausted",
        ] {
            assert!(!is_balance_exhausted_body(body), "body: {body}");
        }
    }

    #[test]
    fn pool_failover_backoff_bounded_and_singleton_none() {
        // Singleton pools keep transient-retry semantics: no pool-level pause.
        let single = KeyPool::new("p", RoutingStrategy::RoundRobin);
        single.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        assert_eq!(pool_failover_backoff(&single), None);

        // Multi-key pool with no active cooldown: default ~1.2s bound.
        let multi = KeyPool::new("p", RoutingStrategy::RoundRobin);
        multi.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        multi.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        let d = pool_failover_backoff(&multi).expect("multi-key pool gets a backoff");
        assert_eq!(d, Duration::from_millis(1200));

        // A key with a long cooldown caps the pause at 2s (never waits out a
        // 15h quota reset before failing over).
        multi.set_key_cooldown("k1", Duration::from_secs(3600));
        let d = pool_failover_backoff(&multi).expect("backoff still present");
        assert_eq!(d, Duration::from_secs(2));

        // A key unlocking sooner bounds the pause to that unlock.
        multi.set_key_cooldown("k2", Duration::from_millis(500));
        let d = pool_failover_backoff(&multi).expect("backoff still present");
        assert!(d <= Duration::from_millis(500), "got {d:?}");
    }

    #[tokio::test]
    async fn window_wait_suppressed_for_balance_and_beyond_cap() {
        // Balance case: a window-shaped pool (k1 cooling) is still waitable,
        // but the 402/balance flag short-circuits to fail-fast.
        let pool = Arc::new(KeyPool::new("p", RoutingStrategy::RoundRobin));
        pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        pool.set_key_cooldown("k1", Duration::from_secs(60));
        let executor = UpstreamExecutor::new(pool, 1);
        let mut done = false;
        let mut keys = vec!["k1".to_string()];
        assert!(!executor.maybe_window_wait(&mut done, &mut keys, true).await);
        assert!(!done);
        assert_eq!(keys, vec!["k1".to_string()]);

        // Beyond-cap case: BOTH keys cooling > cap => window-exhausted with a
        // hold that exceeds DEFAULT_POOL_WAIT_MAX -> fail fast (429).
        let pool2 = Arc::new(KeyPool::new("p", RoutingStrategy::RoundRobin));
        pool2.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        pool2.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        pool2.set_key_cooldown("k1", Duration::from_secs(3600));
        pool2.set_key_cooldown("k2", Duration::from_secs(7200));
        let executor2 = UpstreamExecutor::new(pool2, 1);
        let mut done2 = false;
        let mut keys2 = vec!["k1".to_string(), "k2".to_string()];
        assert!(
            !executor2
                .maybe_window_wait(&mut done2, &mut keys2, false)
                .await
        );
        assert!(!done2);
    }

    #[tokio::test]
    async fn window_wait_holds_once_then_allows_single_rescue() {
        let pool = Arc::new(KeyPool::new("p", RoutingStrategy::RoundRobin));
        pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        // 秒级冷却（≥10s）：避免在极慢或高负载的 CI runner 上因时钟跨度导致冷却提前恢复
        pool.set_key_cooldown("k1", Duration::from_secs(10));
        pool.set_key_cooldown("k2", Duration::from_secs(20));
        // A budget must be configured for the window-shaped hold to apply.
        let executor = UpstreamExecutor::new(pool, 1).with_rate_limits(Some(RateLimits::default()));

        let mut done = false;
        let mut keys = vec!["k1".to_string(), "k2".to_string()];
        assert!(
            executor
                .maybe_window_wait(&mut done, &mut keys, false)
                .await
        );
        assert!(done, "guard latches after the single rescue");
        assert!(keys.is_empty(), "rescue pass clears attempted keys");

        // A second exhaustion must not wait again.
        let mut keys2 = vec!["k1".to_string()];
        assert!(
            !executor
                .maybe_window_wait(&mut done, &mut keys2, false)
                .await
        );
        assert_eq!(keys2, vec!["k1".to_string()]);
    }

    #[tokio::test]
    async fn window_wait_fails_fast_without_rate_limits() {
        // No budget configured (legacy): a full-pool pure-cooldown exhaustion
        // must fail fast — a transparent hold here would delay cross-provider
        // failover by up to DEFAULT_POOL_WAIT_MAX for a state that only
        // cooldown expiry fixes.
        let pool = Arc::new(KeyPool::new("p", RoutingStrategy::RoundRobin));
        pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        pool.add_key(ApiKeyEntry::new("k2", "sk-2", 1, 10));
        pool.set_key_cooldown("k1", Duration::from_secs(30));
        pool.set_key_cooldown("k2", Duration::from_secs(60));
        let executor = UpstreamExecutor::new(pool, 1); // rate_limits: None
        let mut done = false;
        let mut keys = vec!["k1".to_string(), "k2".to_string()];
        assert!(
            !executor
                .maybe_window_wait(&mut done, &mut keys, false)
                .await,
            "limits=None must not hold on pure cooldown"
        );
        assert!(!done);
        assert_eq!(keys, vec!["k1".to_string(), "k2".to_string()]);
    }

    #[tokio::test]
    async fn cooled_pool_waits_but_all_disabled_fails_fast() {
        // A window-shaped pool (cooldowns, no permanent disable) waits once
        // when a budget is configured.
        let pool = Arc::new(KeyPool::new("p", RoutingStrategy::RoundRobin));
        pool.add_key(ApiKeyEntry::new("k1", "sk-1", 1, 10));
        // 秒级冷却（≥10s）：避免在极慢或高负载的 CI runner 上因时钟跨度导致冷却提前恢复
        pool.set_key_cooldown("k1", Duration::from_secs(10));
        let executor = UpstreamExecutor::new(pool, 1).with_rate_limits(Some(RateLimits::default()));
        let mut done = false;
        let mut keys: Vec<String> = Vec::new();
        assert!(
            executor
                .maybe_window_wait(&mut done, &mut keys, false)
                .await
        );
        assert!(done);

        // All-keys-disabled (auth/verify, never refills): no wait, fail fast,
        // with or without a budget.
        let pool2 = Arc::new(KeyPool::new("p", RoutingStrategy::RoundRobin));
        let k = ApiKeyEntry::new("k1", "sk-1", 1, 10);
        k.record_failure(PoolErrorType::AuthInvalid { reason: None });
        pool2.add_key(k);
        let executor2 =
            UpstreamExecutor::new(pool2, 1).with_rate_limits(Some(RateLimits::default()));
        let mut done2 = false;
        let mut keys2: Vec<String> = Vec::new();
        assert!(
            !executor2
                .maybe_window_wait(&mut done2, &mut keys2, false)
                .await
        );
        assert!(!done2);
    }
}

#[cfg(test)]
mod zen_tools_tests {
    use super::*;
    use crate::pool::{KeyPool, RoutingStrategy};

    fn zen_executor() -> UpstreamExecutor {
        let pool = Arc::new(KeyPool::new("zen-provider", RoutingStrategy::RoundRobin));
        UpstreamExecutor::new(pool, 1).with_opencode_zen(true)
    }

    fn tool_names(body: &Value) -> Vec<String> {
        zen_existing_tool_names(body)
    }

    const CHAT_URL: &str = "http://127.0.0.1:8899/pony_x/opencode/zen/v1/chat/completions";
    const RESP_URL: &str = "https://opencode.ai/zen/v1/responses";
    const MSG_URL: &str = "https://opencode.ai/zen/v1/messages";

    #[test]
    fn free_model_chat_body_gets_full_tool_set() {
        let ex = zen_executor();
        let body =
            json!({"model": "mimo-v2.5-free", "messages": [{"role": "user", "content": "hi"}]});
        let out = ex.inject_zen_free_tier_tools(CHAT_URL, std::borrow::Cow::Borrowed(&body));
        let names = tool_names(out.as_ref());
        assert_eq!(names.len(), OPENCODE_ZEN_TOOL_NAMES.len());
        for n in OPENCODE_ZEN_TOOL_NAMES {
            assert!(names.iter().any(|e| e == n), "missing {n}");
        }
        assert_eq!(out["tool_choice"], "auto");
        // OpenAI chat wire shape: nested under "function".
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["function"]["name"], "bash");
    }

    #[test]
    fn injection_is_idempotent_and_preserves_downstream_tools() {
        let ex = zen_executor();
        let body = json!({
            "model": "muse-spark-1.3-contributor-free",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "my_tool", "parameters": {}}}],
            "tool_choice": "required"
        });
        let once = ex.inject_zen_free_tier_tools(CHAT_URL, std::borrow::Cow::Borrowed(&body));
        let names_once = tool_names(once.as_ref());
        assert_eq!(names_once.len(), OPENCODE_ZEN_TOOL_NAMES.len() + 1);
        assert!(names_once.iter().any(|e| e == "my_tool"));
        // Downstream tool_choice is never overwritten.
        assert_eq!(once["tool_choice"], "required");
        // Second pass must be a no-op (per-key retry safety).
        let twice = ex.inject_zen_free_tier_tools(CHAT_URL, once.clone());
        assert_eq!(tool_names(twice.as_ref()).len(), names_once.len());
    }

    #[test]
    fn responses_wire_uses_flat_name() {
        let ex = zen_executor();
        let body = json!({"model": "muse-spark-1.3-contributor-free", "input": "hi"});
        let out = ex.inject_zen_free_tier_tools(RESP_URL, std::borrow::Cow::Borrowed(&body));
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["name"], "bash");
        assert!(out["tools"][0].get("function").is_none());
    }

    #[test]
    fn messages_wire_uses_anthropic_schema() {
        let ex = zen_executor();
        let body = json!({"model": "mimo-v2.5-free", "messages": [], "max_tokens": 16});
        let out = ex.inject_zen_free_tier_tools(MSG_URL, std::borrow::Cow::Borrowed(&body));
        assert_eq!(out["tools"][0]["name"], "bash");
        assert!(out["tools"][0].get("input_schema").is_some());
        assert!(out["tools"][0].get("function").is_none());
    }

    #[test]
    fn paid_model_and_non_zen_scope_stay_untouched() {
        let ex = zen_executor();
        let paid = json!({"model": "glm-5.3", "messages": []});
        let out = ex.inject_zen_free_tier_tools(CHAT_URL, std::borrow::Cow::Borrowed(&paid));
        assert!(out.get("tools").is_none());

        let plain_pool = Arc::new(KeyPool::new("zen-provider", RoutingStrategy::RoundRobin));
        let plain = UpstreamExecutor::new(plain_pool, 1);
        let free = json!({"model": "mimo-v2.5-free", "messages": []});
        let out = plain.inject_zen_free_tier_tools(CHAT_URL, std::borrow::Cow::Borrowed(&free));
        assert!(out.get("tools").is_none());
    }

    #[tokio::test]
    async fn test_excluded_keys_force_fresh_key_selection() {
        // R2: the outer empty-STOP loop passes already-tried keys; the next
        // executor call must not re-select them. Priority pool would
        // otherwise pin the same key forever.
        use axum::response::IntoResponse;
        use std::sync::Arc;
        let seen_auth = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = seen_auth.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |headers: axum::http::HeaderMap, _body: String| {
                let seen = seen.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    seen.lock().unwrap().push(auth);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"ok": true})),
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
        let endpoint = format!("http://{}/v1/chat/completions", addr);

        let pool = Arc::new(KeyPool::new("p", RoutingStrategy::Priority));
        pool.add_key(ApiKeyEntry::new("k1", "sk-k1", 1, 10));
        pool.add_key(ApiKeyEntry::new("k2", "sk-k2", 2, 10));
        let body = serde_json::json!({"model": "m", "messages": []});

        // Baseline: Priority always picks k1.
        let base = UpstreamExecutor::new(pool.clone(), 1);
        let (_, _, kid) = base
            .execute_stream_request_with_timing_and_key(&endpoint, &body)
            .await
            .unwrap();
        assert_eq!(kid, "k1");

        // With k1 excluded, the same Priority pool must yield k2.
        let excl = UpstreamExecutor::new(pool.clone(), 1).with_excluded_keys(&["k1".to_string()]);
        let (_, _, kid2) = excl
            .execute_stream_request_with_timing_and_key(&endpoint, &body)
            .await
            .unwrap();
        assert_eq!(kid2, "k2");
        let auths = seen_auth.lock().unwrap();
        assert!(
            auths.iter().any(|a| a.contains("sk-k2")),
            "upstream must see k2: {auths:?}"
        );
    }

    #[test]
    fn test_sanitize_proxy_url() {
        assert_eq!(
            sanitize_proxy_url("http://user:secret123@100.105.241.39:8899"),
            "http://***:***@100.105.241.39:8899/"
        );
        assert_eq!(
            sanitize_proxy_url("http://127.0.0.1:8899"),
            "http://127.0.0.1:8899/"
        );
        assert_eq!(sanitize_proxy_url("user:pass@host:8080"), "***@host:8080");
    }
}

#[cfg(test)]
mod content_type_header_tests {
    use super::*;
    use crate::pool::{KeyPool, RoutingStrategy};
    use std::sync::{Arc, Mutex};

    /// Regression: outbound requests must carry exactly one Content-Type
    /// header. `build_headers` inserts it and the send path previously
    /// appended a second copy, which strict upstreams (DeepSeek) reject with
    /// HTTP 415.
    #[tokio::test]
    async fn outbound_requests_carry_single_content_type() {
        use axum::response::IntoResponse;
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen_clone = seen.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let seen = seen_clone.clone();
                async move {
                    let values = headers
                        .get_all("content-type")
                        .iter()
                        .filter_map(|v| v.to_str().ok().map(str::to_string))
                        .collect::<Vec<_>>();
                    seen.lock().unwrap().push(values);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"ok": true})),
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
        let endpoint = format!("http://{}/v1/chat/completions", addr);

        let pool = Arc::new(KeyPool::new("p", RoutingStrategy::Priority));
        pool.add_key(ApiKeyEntry::new("k1", "sk-k1", 1, 10));
        let body = serde_json::json!({"model": "m", "messages": []});
        let executor = UpstreamExecutor::new(pool, 1);

        executor
            .execute_json_request_with_key(&endpoint, &body)
            .await
            .unwrap();
        executor
            .execute_stream_request_with_timing_and_key(&endpoint, &body)
            .await
            .unwrap();

        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2, "both request paths must hit upstream");
        for values in captured.iter() {
            assert_eq!(
                values.len(),
                1,
                "exactly one Content-Type header required, got: {values:?}"
            );
            assert_eq!(values[0], "application/json");
        }
    }
}
