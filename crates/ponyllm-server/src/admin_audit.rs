//! G4: persistent audit trail for admin write operations (append-only JSONL).
//!
//! Contract: `.dev-team/contracts/admin-write-hardgate.md` §G4. Every
//! *successful* provider/model create/update/delete appends exactly one line to
//! `<config dir>/admin-audit-YYYYMMDD.jsonl`. Writes rejected by G1/G2/G3 never
//! land here, so the file stays a record of what actually changed the live
//! configuration.
//!
//! Failure semantics: an audit failure must never fail the business write it
//! describes — the write already succeeded, so we only `tracing::warn!`.

use std::io::Write;
use std::path::Path;

/// One admin write audit record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminAuditRecord {
    pub ts_ms: u64,
    pub action: String,
    pub actor: String,
    pub source_ip: String,
    pub target: String,
    pub config_version_before: u64,
    pub config_version_after: u64,
    pub detail: serde_json::Value,
}

/// Epoch milliseconds — the audit timeline unit.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn header_str<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Extract the acting principal from the request headers (`X-Admin-Actor`).
///
/// The bearer token is shared by every operator, so attribution needs an
/// explicit header; a missing header is recorded as `anonymous` rather than
/// dropped, because "we do not know who did it" is itself audit-worthy.
pub fn actor_from_headers(headers: &axum::http::HeaderMap) -> String {
    header_str(headers, "x-admin-actor")
        .unwrap_or("anonymous")
        .to_string()
}

/// Extract the originating client IP from the request headers.
///
/// `X-Forwarded-For` first hop → `X-Real-IP` → `unknown`. Only the first XFF
/// segment is used: later segments are caller-appendable and would let a writer
/// forge its own audit trail.
pub fn source_ip_from_headers(headers: &axum::http::HeaderMap) -> String {
    if let Some(resolved) = header_str(headers, "x-resolved-client-ip") {
        return resolved.to_string();
    }
    if let Some(xff) = header_str(headers, "x-forwarded-for") {
        if let Some(first) = xff
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return first.to_string();
        }
    }
    header_str(headers, "x-real-ip")
        .unwrap_or("unknown")
        .to_string()
}

/// Append one audit record to `<config_dir>/admin-audit-YYYYMMDD.jsonl`.
///
/// Failures are logged with `tracing::warn!` and must never affect the outcome
/// of the business write.
pub fn append_admin_audit(config_dir: &Path, record: &AdminAuditRecord) {
    let day = chrono::Utc::now().format("%Y%m%d").to_string();
    let path = config_dir.join(format!("admin-audit-{}.jsonl", day));

    let line = match serde_json::to_string(record) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(error = %e, action = %record.action, "admin audit record serialization failed; business write kept");
            return;
        }
    };

    if let Err(e) = std::fs::create_dir_all(config_dir) {
        tracing::warn!(
            error = %e,
            dir = %config_dir.display(),
            action = %record.action,
            "admin audit directory unavailable; business write kept"
        );
        return;
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    // Audit lines carry operator identity and upstream topology: owner-only,
    // same posture as the config file itself.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    match opts.open(&path) {
        Ok(mut f) => {
            if let Err(e) = writeln!(f, "{}", line) {
                tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    action = %record.action,
                    "admin audit append failed; business write kept"
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                action = %record.action,
                "admin audit file unavailable; business write kept"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn actor_defaults_to_anonymous_and_reads_header() {
        let mut h = HeaderMap::new();
        assert_eq!(actor_from_headers(&h), "anonymous");
        h.insert("x-admin-actor", HeaderValue::from_static("alice"));
        assert_eq!(actor_from_headers(&h), "alice");
        h.insert("x-admin-actor", HeaderValue::from_static("   "));
        assert_eq!(actor_from_headers(&h), "anonymous");
    }

    #[test]
    fn source_ip_prefers_first_xff_hop_then_real_ip_then_unknown() {
        let mut h = HeaderMap::new();
        assert_eq!(source_ip_from_headers(&h), "unknown");
        h.insert("x-real-ip", HeaderValue::from_static("198.51.100.9"));
        assert_eq!(source_ip_from_headers(&h), "198.51.100.9");
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.7, 10.0.0.1"),
        );
        assert_eq!(source_ip_from_headers(&h), "203.0.113.7");
    }

    #[test]
    fn append_writes_one_json_line_per_record() {
        let dir = std::env::temp_dir().join(format!("ponyllm-audit-{}", now_ms()));
        let rec = AdminAuditRecord {
            ts_ms: now_ms(),
            action: "provider.create".to_string(),
            actor: "alice".to_string(),
            source_ip: "203.0.113.7".to_string(),
            target: "p1".to_string(),
            config_version_before: 0,
            config_version_after: 1,
            detail: serde_json::json!({"wildcard_if_match": false}),
        };
        append_admin_audit(&dir, &rec);
        append_admin_audit(&dir, &rec);

        let day = chrono::Utc::now().format("%Y%m%d").to_string();
        let path = dir.join(format!("admin-audit-{}.jsonl", day));
        let body = std::fs::read_to_string(&path).expect("audit file must exist");
        assert_eq!(body.lines().count(), 2);
        let parsed: AdminAuditRecord = serde_json::from_str(body.lines().next().unwrap()).unwrap();
        assert_eq!(parsed.action, "provider.create");
        assert_eq!(parsed.config_version_after, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
