//! Egress-pool config surface tests (contract C1 + C3).
//!
//! C1 — `[providers.<name>]` gains `egress_pool` (list of egress entries) and
//!     `egress_strategy` (optional, defaults to `round_robin`):
//!     - TOML parse + serialize round-trip keeps the pool list order and the
//!       strategy verbatim;
//!     - a legacy provider WITHOUT the new fields keeps `proxy` untouched and
//!       resolves to an empty pool (zero migration / proxy semantics).
//! C3 — per-entry validation: `direct` / `none` / empty are legal; http(s)
//!     proxies to public or loopback targets are legal; `socks5`/`socks5h`
//!     entries are REFUSED (contract v3: this workspace's reqwest is built
//!     without the `socks` feature, so such an entry would silently dial
//!     direct); invalid schemes, missing hosts, and private / link-local /
//!     metadata targets are refused (same SSRF posture as the existing proxy
//!     guard).
//!
//! These tests target the ASSUMED frozen interface:
//! - `ProviderSection::egress_pool: Vec<String>` (empty = legacy proxy semantics)
//! - `ProviderSection::egress_strategy: String` (default `"round_robin"`)
//! - `ponyllm_config::validate_egress_entry(raw: &str) -> Result<(), String>`
//!   (may be implemented in ponyllm-config or re-exported from the egress
//!   guard — the tests only depend on the name and the policy below).

use ponyllm_config::validate_egress_entry;
use ponyllm_config::{ConfigFile, ProviderSection};

/// A provider with a full pool: one direct egress + two proxies.
const POOLED_TOML: &str = r#"
[gateway]
bind = "127.0.0.1:8080"
api_key = "sk-test"

[providers.opencode-zen]
base_url = "https://opencode.ai/zen"
default_model = "zen-free"
strategy = "round_robin"
egress_pool = ["direct", "http://127.0.0.1:8899", "socks5://egress-1.example.com:1080"]
egress_strategy = "round_robin"
keys = [ { id = "zen-1", api_key = "sk-zen-1", priority = 1, weight = 10 } ]
"#;

/// A provider with a pool but no explicit `egress_strategy` (default check).
const POOLED_NO_STRATEGY_TOML: &str = r#"
[gateway]
bind = "127.0.0.1:8080"
api_key = "sk-test"

[providers.opencode-zen]
base_url = "https://opencode.ai/zen"
default_model = "zen-free"
strategy = "round_robin"
egress_pool = ["direct"]
keys = [ { id = "zen-1", api_key = "sk-zen-1", priority = 1, weight = 10 } ]
"#;

/// A legacy provider: only the single `proxy` field, no egress fields at all.
const LEGACY_PROXY_TOML: &str = r#"
[gateway]
bind = "127.0.0.1:8080"
api_key = "sk-test"

[providers.opencode-zen]
base_url = "https://opencode.ai/zen"
default_model = "zen-free"
strategy = "round_robin"
proxy = "http://127.0.0.1:8899"
keys = [ { id = "zen-1", api_key = "sk-zen-1", priority = 1, weight = 10 } ]
"#;

fn parse_provider(toml: &str) -> ProviderSection {
    let cfg: ConfigFile = toml::from_str(toml).expect("TOML must parse");
    cfg.providers
        .get("opencode-zen")
        .expect("provider opencode-zen must exist")
        .clone(),
    spend_caps: Vec::new(),
    fallback_base_urls: Vec::new(),
    off_until: None,
}

// ---------- C1: parse / default / round-trip ----------

#[test]
fn c1_egress_pool_toml_parses_list_in_order() {
    let p = parse_provider(POOLED_TOML);
    assert_eq!(
        p.egress_pool,
        vec![
            "direct".to_string(),
            "http://127.0.0.1:8899".to_string(),
            "socks5://egress-1.example.com:1080".to_string(),
        ],
        "pool entries must parse verbatim and keep their order"
    );
    assert_eq!(p.egress_strategy, "round_robin");
}

#[test]
fn c1_egress_strategy_defaults_to_round_robin() {
    let p = parse_provider(POOLED_NO_STRATEGY_TOML);
    assert!(!p.egress_pool.is_empty());
    assert_eq!(
        p.egress_strategy, "round_robin",
        "missing egress_strategy must default to round_robin"
    );
}

#[test]
fn c1_egress_pool_serialize_round_trips() {
    let original = parse_provider(POOLED_TOML);
    let serialized = toml::to_string(&original).expect("serialize must not fail");
    // Round-trip at provider-section granularity: the bare section serializes
    // to a top-level TOML table (no `[providers.<name>]` wrapper — that key
    // is ConfigFile's business), so it must reparse as `ProviderSection`.
    let round: ProviderSection =
        toml::from_str(&serialized).expect("serialized TOML must reparse as a provider");
    assert_eq!(
        round.egress_pool, original.egress_pool,
        "round trip must preserve the pool list and order"
    );
    assert_eq!(round.egress_strategy, original.egress_strategy);
    assert_eq!(round.base_url, original.base_url);
    assert_eq!(round.proxy, original.proxy);
}

#[test]
fn c1_empty_pool_keeps_legacy_proxy_semantics() {
    let p = parse_provider(LEGACY_PROXY_TOML);
    assert!(
        p.egress_pool.is_empty(),
        "legacy provider must parse with an empty egress pool (zero migration)"
    );
    assert_eq!(
        p.egress_strategy, "round_robin",
        "legacy provider still defaults to round_robin"
    );
    assert_eq!(
        p.proxy.as_deref(),
        Some("http://127.0.0.1:8899"),
        "the single-proxy field must stay untouched when no pool is configured"
    );

    // Round trip keeps the proxy and stays pool-less (same section-level
    // granularity as c1_egress_pool_serialize_round_trips).
    let serialized = toml::to_string(&p).expect("serialize must not fail");
    let round: ProviderSection = toml::from_str(&serialized).expect("must reparse as a provider");
    assert!(round.egress_pool.is_empty());
    assert_eq!(round.proxy.as_deref(), Some("http://127.0.0.1:8899"));
}

// ---------- C3: entry validation ----------

#[test]
fn c3_validate_egress_accepts_direct_none_and_empty() {
    for entry in ["direct", "none", "  ", ""] {
        assert!(
            validate_egress_entry(entry).is_ok(),
            "entry '{entry:?}' must be legal (direct/none/empty = gateway node egress)"
        );
    }
}

#[test]
fn c3_validate_egress_accepts_public_and_loopback_proxies() {
    for entry in [
        "http://127.0.0.1:8899",            // local pproxy — documented shape
        "http://localhost:7890",            // local pproxy hostname form
        "http://1.2.3.4:8899",              // public literal IP
        "http://egress-1.example.com:8899", // public hostname
        "https://egress-2.example.com:443",
        "http://user:pass@egress.example.com:8899", // public hostname + userinfo (legal proxy credential)
    ] {
        assert!(
            validate_egress_entry(entry).is_ok(),
            "entry '{entry}' must be accepted as a proxy egress"
        );
    }
}

/// Contract v3 (Lead ruling, 2026-10-23): `socks5` / `socks5h` entries must be
/// refused — the workspace `reqwest` is compiled without the `socks` feature,
/// so accepting one would make the runtime fall back to a DIRECT dial (silent
/// egress de-coupling). The message must name the socks scheme for operators.
#[test]
fn c3_validate_egress_rejects_socks5_proxies() {
    for entry in [
        "socks5://192.0.2.10:1080",             // public target, still refused
        "socks5h://192.0.2.10:1080",            // remote-DNS variant, still refused
        "socks5://[2606:4700:4700::1111]:1080", // IPv6 target, still refused
        "socks5://127.0.0.1:1080",              // loopback proxy, still refused
    ] {
        let err = validate_egress_entry(entry).err().unwrap_or_else(|| {
            panic!(
                "entry '{entry}' must be refused (no reqwest socks feature), but it was accepted"
            )
        });
        assert!(
            err.to_ascii_lowercase().contains("socks"),
            "refusal for '{entry}' must name the socks scheme, got '{err}'"
        );
    }
}

/// Contract v4 C4/M1 (config entry point): IPv6 literals carrying an embedded
/// private / metadata IPv4 — 6to4 `2002::/16`, Teredo `2001::/32`, ISATAP
/// `::5efe:` / `::200:5efe:` — must be refused, while global unicast IPv6 stays
/// legal. Fixtures embed `10.0.0.1` / `169.254.169.254` (never loopback, whose
/// allowance is environment-dependent).
#[test]
fn c3_validate_egress_rejects_ipv6_embedded_ipv4_families() {
    for entry in [
        // 6to4 2002::/16
        "http://[2002:0a00:0001::1]:8899", // embedded 10.0.0.1
        "http://[2002:a9fe:a9fe::1]:8899", // embedded 169.254.169.254
        // Teredo 2001::/32 — embedded server IPv4
        "http://[2001:0:0a00:0001::1]:8899", // server IPv4 10.0.0.1
        // Teredo 2001::/32 — obfuscated client IPv4 (^0xffffffff)
        "http://[2001:0:0:0:0:0:f5ff:fffe]:8899", // client IPv4 10.0.0.1
        "http://[2001:0:0:0:0:0:5601:5601]:8899", // client IPv4 169.254.169.254
        // ISATAP interface IDs under an otherwise-public prefix
        "http://[2001:db8:1::5efe:0a00:0001]:8899", // ::5efe: 10.0.0.1
        "http://[2001:db8:2::200:5efe:a9fe:a9fe]:8899", // ::200:5efe: 169.254.169.254
    ] {
        assert!(
            validate_egress_entry(entry).is_err(),
            "entry '{entry}' must be refused (embedded IPv4 bypass)"
        );
    }

    // Over-tightening guard: real global unicast IPv6 stays legal.
    for entry in [
        "http://[2001:db8::1]:8899",
        "https://[2606:4700:4700::1111]:443",
        "https://[2001:4860:4860::8888]:443",
    ] {
        validate_egress_entry(entry)
            .unwrap_or_else(|e| panic!("entry '{entry}' must stay legal (public IPv6), got {e:?}"));
    }
}

#[test]
fn c3_validate_egress_rejects_bad_scheme_and_missing_host() {
    for entry in [
        "ftp://example.com:21",  // unsupported scheme
        "gopher://example.com/", // unsupported scheme
        "file:///etc/passwd",    // unsupported scheme
        "no-scheme-here",        // not scheme://host:port
        "http://",               // no host
    ] {
        assert!(
            validate_egress_entry(entry).is_err(),
            "entry '{entry}' must be refused (scheme/host policy)"
        );
    }
}

#[test]
fn c3_validate_egress_rejects_private_linklocal_and_metadata_targets() {
    for entry in [
        "http://10.0.0.5:8080",               // private 10/8
        "http://172.16.9.9:3128",             // private 172.16/12
        "http://192.168.1.1:3128",            // private 192.168/16
        "http://169.254.169.254:80",          // link-local / cloud metadata
        "http://metadata.google.internal:80", // metadata hostname
        "http://x.svc.cluster.local:8080",    // k8s in-cluster name
        "http://[::ffff:10.0.0.1]:8080",      // IPv4-mapped bypass
        "http://[fe80::1]:8080",              // IPv6 link-local
    ] {
        assert!(
            validate_egress_entry(entry).is_err(),
            "entry '{entry}' must be refused (SSRF / private / metadata policy)"
        );
    }
}

/// C3 SSRF-bypass forms (adversarial review): alternate IPv4 encodings,
/// fragment tricks and whitespace-in-host must ALL be refused — a hand-rolled
/// `scheme://host:port` splitter must never misparse these into a loopback/
/// hostname pass while a real URL parser would dial the private/metadata
/// target (URL-parser disagreement = classic SSRF).
#[test]
fn c3_validate_egress_rejects_ssrf_bypass_forms() {
    for entry in [
        // hex IPv4 encoding of 10.0.0.5 — must not pass as "hostname".
        "http://0xa000005:3128",
        // octal IPv4 encoding of 10.0.0.5 (012 = 10).
        "http://012.0.0.5:3128",
        // Fragment trick: a real URL parser reads host=10.0.0.5 (private);
        // a naive rsplit('@') sees 127.0.0.1 (loopback → wrongly allowed).
        "http://10.0.0.5:8080#@127.0.0.1",
        "http://169.254.169.254#@127.0.0.1",
        "http://metadata.google.internal#@127.0.0.1",
        // Whitespace inside the URL: reqwest::Url refuses it; the validator
        // must too (no silent trim-and-fallback to a "hostname" pass).
        "http:// 10.0.0.5:8080",
    ] {
        assert!(
            validate_egress_entry(entry).is_err(),
            "entry '{entry}' must be refused (SSRF bypass form)"
        );
    }
}
