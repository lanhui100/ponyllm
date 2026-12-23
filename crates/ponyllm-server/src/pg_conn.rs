//! Shared PostgreSQL connection & TLS connector helpers for `ponyllm-server`.
//!
//! Single source of truth for `PONYLLM_LOCK_DATABASE_URL`, `PONYLLM_LOCK_SSLMODE`,
//! `PONYLLM_LOCK_CA_FILE`, and `postgres_rustls::MakeTlsConnector` construction,
//! shared by `cluster_telemetry` and `refresh_lock`.

use tokio_postgres::NoTls;

/// Read `(dsn, sslmode)` from `PONYLLM_LOCK_DATABASE_URL` and `PONYLLM_LOCK_SSLMODE`.
/// Returns `None` when `PONYLLM_LOCK_DATABASE_URL` is unset or blank.
pub fn lock_db_env() -> Option<(String, String)> {
    let dsn = std::env::var("PONYLLM_LOCK_DATABASE_URL").ok()?;
    if dsn.trim().is_empty() {
        return None;
    }
    let sslmode = std::env::var("PONYLLM_LOCK_SSLMODE")
        .unwrap_or_else(|_| "require".to_string())
        .to_ascii_lowercase();
    Some((dsn, sslmode))
}

/// Trust roots for the lock DB TLS channel (best-effort, additive):
/// 1. `PONYLLM_LOCK_CA_FILE` — a PEM bundle with the lock DB's CA (self-signed
///    or internal), when the operator provides one;
/// 2. the OS native trust store (`rustls-native-certs`).
/// An empty-but-present store is fine only when `PONYLLM_LOCK_CA_FILE` is set;
/// otherwise the handshake fails closed against the PG server cert (`require`
/// enforces verify-full semantics).
pub fn load_lock_roots() -> rustls::RootCertStore {
    let mut store = rustls::RootCertStore::empty();
    if let Some(ca_path) = std::env::var("PONYLLM_LOCK_CA_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        match std::fs::File::open(&ca_path) {
            Ok(mut file) => {
                let mut reader = std::io::BufReader::new(&mut file);
                let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
                    .filter_map(Result::ok)
                    .collect();
                if certs.is_empty() {
                    tracing::warn!(
                        ca_file = %ca_path,
                        "PONYLLM_LOCK_CA_FILE contained no PEM certs — lock DB handshake will fail closed"
                    );
                } else {
                    for cert in certs.clone() {
                        let _ = store.add(cert);
                    }
                    tracing::info!(
                        ca_file = %ca_path,
                        certs = certs.len(),
                        "lock DB TLS: loaded custom CA bundle"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    ca_file = %ca_path,
                    error = %e,
                    "PONYLLM_LOCK_CA_FILE not readable — lock DB handshake will fail closed"
                );
            }
        }
    }
    let result = rustls_native_certs::load_native_certs();
    for cert in result.certs {
        let _ = store.add(cert);
    }
    for err in result.errors {
        tracing::warn!("rustls native cert load error: {}", err);
    }
    store
}

static CACHED_LOCK_TLS_CONFIG: std::sync::OnceLock<
    parking_lot::Mutex<Option<(Option<String>, std::sync::Arc<rustls::ClientConfig>)>>,
> = std::sync::OnceLock::new();

/// Build the canonical `postgres_rustls::MakeTlsConnector` using [`load_lock_roots`],
/// caching the `rustls::ClientConfig` keyed by `PONYLLM_LOCK_CA_FILE` to avoid
/// reloading OS native certs and CA files on every PostgreSQL connection.
pub fn build_lock_tls_connector() -> postgres_rustls::MakeTlsConnector {
    let ca_key = std::env::var("PONYLLM_LOCK_CA_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let cache = CACHED_LOCK_TLS_CONFIG.get_or_init(|| parking_lot::Mutex::new(None));
    let mut guard = cache.lock();
    let cfg = match guard.as_ref() {
        Some((cached_key, cached_cfg)) if *cached_key == ca_key => cached_cfg.clone(),
        _ => {
            let built = std::sync::Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(load_lock_roots())
                    .with_no_client_auth(),
            );
            *guard = Some((ca_key, built.clone()));
            built
        }
    };
    postgres_rustls::MakeTlsConnector::new(tokio_rustls::TlsConnector::from(cfg))
}

fn spawn_pg_connection<S>(
    client: tokio_postgres::Client,
    connection: tokio_postgres::Connection<tokio_postgres::Socket, S>,
    log_label: &'static str,
) -> tokio_postgres::Client
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::warn!(error = %e, "{} PG connection error", log_label);
        }
    });
    client
}

/// Connect to the shared lock/telemetry PostgreSQL database using `sslmode`
/// (`"disable"` uses `NoTls`; all other values use rustls TLS via [`build_lock_tls_connector`]).
pub async fn connect_lock_db(
    dsn: &str,
    sslmode: &str,
    log_label: &'static str,
) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    if sslmode == "disable" {
        let (client, connection) = tokio_postgres::connect(dsn, NoTls).await?;
        Ok(spawn_pg_connection(client, connection, log_label))
    } else {
        let tls = build_lock_tls_connector();
        let (client, connection) = tokio_postgres::connect(dsn, tls).await?;
        Ok(spawn_pg_connection(client, connection, log_label))
    }
}
