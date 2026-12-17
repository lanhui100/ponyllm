use super::*;

#[cfg(test)]
mod antigravity_redirect_uri_tests {
    use super::validate_antigravity_redirect_uri;

    #[test]
    fn loopback_localhost_any_port_ok() {
        assert!(validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback").is_ok());
        assert!(validate_antigravity_redirect_uri("http://localhost:8080/oauth2callback").is_ok());
        assert!(validate_antigravity_redirect_uri("http://127.0.0.1:51121/oauth2callback").is_ok());
        assert!(
            validate_antigravity_redirect_uri("https://localhost:51121/oauth2callback").is_ok()
        );
    }

    #[test]
    fn public_domain_rejected_with_actionable_message() {
        let err = validate_antigravity_redirect_uri("https://tokens.ponyjob.top/oauth2callback")
            .unwrap_err();
        assert!(
            err.contains("localhost"),
            "msg must guide to loopback: {err}"
        );
        let err2 = validate_antigravity_redirect_uri("https://evil.example.com/oauth2callback")
            .unwrap_err();
        assert!(err2.contains("localhost"));
    }

    #[test]
    fn wrong_path_or_extra_params_rejected() {
        assert!(validate_antigravity_redirect_uri("http://localhost:51121/").is_err());
        assert!(validate_antigravity_redirect_uri("http://localhost:51121/other").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback?extra=1")
                .is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback#frag")
                .is_err()
        );
        assert!(validate_antigravity_redirect_uri("http://evil.com/oauth2callback").is_err());
        assert!(validate_antigravity_redirect_uri("not-a-url").is_err());
    }

    #[test]
    fn non_canonical_or_userinfo_forms_rejected() {
        // Everything here passes a naive host/path check but would reach Google
        // in a form Google never registered → must fail with our message.
        assert!(validate_antigravity_redirect_uri(
            "http://evil.com@localhost:51121/oauth2callback"
        )
        .is_err());
        assert!(validate_antigravity_redirect_uri(
            "http://localhost:51121/oauth2callback/../oauth2callback"
        )
        .is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost:51121/oauth2callback ").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri(" http://localhost:51121/oauth2callback").is_err()
        );
        assert!(validate_antigravity_redirect_uri("http://localhost:0/oauth2callback").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://LOCALHOST:51121/oauth2callback").is_err()
        );
        assert!(validate_antigravity_redirect_uri("ftp://localhost:51121/oauth2callback").is_err());
        assert!(validate_antigravity_redirect_uri("javascript:alert(1)").is_err());
        assert!(validate_antigravity_redirect_uri("data:text/html,evil").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost.evil.com/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://attacker.com#localhost/oauth2callback")
                .is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://127.0.0.2:51121/oauth2callback").is_err()
        );
        assert!(validate_antigravity_redirect_uri("http://[::1]:51121/oauth2callback").is_err());
        assert!(
            validate_antigravity_redirect_uri("http://localhost:65536/oauth2callback").is_err()
        );
        // Hexadecimal / Octal IP representations and special symbol obfuscation
        assert!(
            validate_antigravity_redirect_uri("http://0x7f.0.0.1:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://0177.0.0.1:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://2130706433:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://0x7f000001:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://localhost%00:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://localhost%20:51121/oauth2callback").is_err()
        );
        assert!(
            validate_antigravity_redirect_uri("http://127.0.0.1%2f@evil.com/oauth2callback")
                .is_err()
        );
    }

    #[test]
    fn pasted_callback_uri_wins_over_payload() {
        use super::resolve_antigravity_redirect_uri;
        // CLI/gateway may have used a non-default loopback port; the pasted URL
        // is what Google bound the code to, so it must drive the exchange.
        assert_eq!(
            resolve_antigravity_redirect_uri(
                Some("http://localhost:51122/oauth2callback".to_string()),
                Some("http://localhost:51121/oauth2callback".to_string()),
            ),
            "http://localhost:51122/oauth2callback"
        );
        assert_eq!(
            resolve_antigravity_redirect_uri(
                None,
                Some("http://localhost:8080/oauth2callback".to_string())
            ),
            "http://localhost:8080/oauth2callback"
        );
        assert_eq!(
            resolve_antigravity_redirect_uri(None, None),
            "http://localhost:51121/oauth2callback"
        );
    }
}

#[cfg(test)]
mod pool_strategy_tests {
    use super::parse_pool_strategy;
    use ponyllm_core::pool::RoutingStrategy;

    #[test]
    fn explicit_round_robin_maps_to_round_robin() {
        // Guard the opt-out: deleting the RR arm must turn this red.
        assert_eq!(
            parse_pool_strategy("round_robin"),
            RoutingStrategy::RoundRobin
        );
        // Normalization matches the CLI serve path (keep in sync).
        assert_eq!(
            parse_pool_strategy(" Round_Robin "),
            RoutingStrategy::RoundRobin
        );
        assert_eq!(
            parse_pool_strategy("ROUND_ROBIN"),
            RoutingStrategy::RoundRobin
        );
    }

    #[test]
    fn priority_and_weighted_aliases() {
        assert_eq!(parse_pool_strategy("priority"), RoutingStrategy::Priority);
        assert_eq!(
            parse_pool_strategy("weighted"),
            RoutingStrategy::WeightedRoundRobin
        );
        assert_eq!(
            parse_pool_strategy("weighted_round_robin"),
            RoutingStrategy::WeightedRoundRobin
        );
    }

    #[test]
    fn unknown_and_empty_fall_back_to_sticky_priority() {
        // Sticky default: typos pin to the primary key (with a warn),
        // never silently rotate.
        assert_eq!(parse_pool_strategy(""), RoutingStrategy::Priority);
        assert_eq!(
            parse_pool_strategy("round-robin"),
            RoutingStrategy::Priority
        );
        assert_eq!(parse_pool_strategy("random"), RoutingStrategy::Priority);
    }
}

#[cfg(test)]
mod b021_store_degraded_response_tests {
    use super::store_degraded_response;

    #[test]
    fn degraded_response_is_503_with_retry_after() {
        let resp = store_degraded_response();
        let status = resp.status();
        let headers = resp.headers();
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            headers.get(axum::http::header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }
}
