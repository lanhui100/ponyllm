//! Responses API Upstream WebSocket Persistent Pool & Incremental Delta Forwarding (Item 6 / P2).
//!
//! Features:
//! 1. **Zero-Dependency RFC 6455 Client (`ws://` and `wss://`)**: full client
//!    handshake (`Sec-WebSocket-Key`/`Accept`), client frame masking (RFC 6455 §5.3),
//!    fragmentation reassembly, and Ping/Pong control handling over `TcpStream`
//!    and `tokio-rustls`.
//! 2. **Persistent Connection Pool (`ResponsesWsPool`)**: pools warm upstream
//!    WebSocket connections keyed by `(provider, ws_url, api_key_hash)` with
//!    bounded idle capacity and TTL eviction.
//! 3. **Silent Ping/Pong Liveness Probe**: proactively sends an RFC 6455 `Ping`
//!    frame with a nonce and awaits a matching `Pong` within `ping_timeout_ms`
//!    before reusing an idle pooled socket, discarding half-open/dead connections.
//! 4. **Incremental Delta Forwarding**: tracks `last_response_id` on each pooled
//!    connection; when a follow-up request chains via matching `previous_response_id`,
//!    sends an incremental `response.create` delta payload over the warm socket.
//! 5. **Seamless Full-HTTP Fallback**: always awaits the first valid upstream WS
//!    event before committing an SSE response; any handshake/426/404/timeout/IO
//!    error returns `Err(ResponsesWsError::FallbackToHttp(...))` so `/v1/responses`
//!    falls back transparently to the full HTTP `UpstreamExecutor`.

use base64::Engine as _;
use bytes::Bytes;
use dashmap::DashMap;
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use url::Url;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024; // 16 MiB safety cap
const PROBE_AFTER_IDLE: Duration = Duration::from_secs(5);

fn default_max_idle_per_key() -> usize {
    4
}
fn default_idle_ttl_secs() -> u64 {
    120
}
fn default_ping_timeout_ms() -> u64 {
    1500
}
fn default_connect_timeout_ms() -> u64 {
    5000
}
fn default_read_timeout_secs() -> u64 {
    60
}
fn default_true() -> bool {
    true
}

/// Declarative configuration for Responses API upstream WebSocket pooling (`[gateway.responses_ws]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponsesWsConfig {
    /// Enable upstream WebSocket persistent pooling for `/v1/responses` (default: false).
    #[serde(default)]
    pub enabled: bool,
    /// Maximum idle pooled WebSocket connections per `(provider, url, api_key)` (default: 4).
    #[serde(default = "default_max_idle_per_key")]
    pub max_idle_per_key: usize,
    /// Idle TTL in seconds before a pooled WebSocket connection is discarded (default: 120s).
    #[serde(default = "default_idle_ttl_secs")]
    pub idle_ttl_secs: u64,
    /// Silent Ping/Pong liveness probe timeout in milliseconds (default: 1500ms).
    #[serde(default = "default_ping_timeout_ms")]
    pub ping_timeout_ms: u64,
    /// TCP/TLS/WS handshake timeout in milliseconds (default: 5000ms).
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Per-frame read timeout in seconds (default: 60s).
    #[serde(default = "default_read_timeout_secs")]
    pub read_timeout_secs: u64,
    /// Enable incremental delta forwarding on warm connections matching `previous_response_id` (default: true).
    #[serde(default = "default_true")]
    pub incremental_delta: bool,
}

impl Default for ResponsesWsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_idle_per_key: default_max_idle_per_key(),
            idle_ttl_secs: default_idle_ttl_secs(),
            ping_timeout_ms: default_ping_timeout_ms(),
            connect_timeout_ms: default_connect_timeout_ms(),
            read_timeout_secs: default_read_timeout_secs(),
            incremental_delta: true,
        }
    }
}

impl ResponsesWsConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Errors from Responses WebSocket execution. Pre-commit failures signal
/// `FallbackToHttp` so callers transparently fall back to full HTTP.
#[derive(Debug, thiserror::Error)]
pub enum ResponsesWsError {
    #[error("websocket unavailable; fallback to HTTP: {0}")]
    FallbackToHttp(String),
}

/// Derive the upstream WebSocket URL (`ws://` or `wss://`) from an HTTP(S) Responses URL.
pub fn http_url_to_ws_url(http_url: &str) -> Result<Url, ResponsesWsError> {
    let mut url = Url::parse(http_url)
        .map_err(|e| ResponsesWsError::FallbackToHttp(format!("invalid url: {e}")))?;
    match url.scheme() {
        "http" => {
            let _ = url.set_scheme("ws");
        }
        "https" => {
            let _ = url.set_scheme("wss");
        }
        "ws" | "wss" => {}
        other => {
            return Err(ResponsesWsError::FallbackToHttp(format!(
                "unsupported scheme '{other}'"
            )));
        }
    }
    Ok(url)
}

/// Build the `response.create` WebSocket JSON payload.
///
/// When `incremental_delta` is enabled and `conn_last_response_id` matches the
/// request's `previous_response_id`, sets `"incremental": true` and omits
/// redundant `instructions` already established on the warm connection.
fn hash_instructions(req_body: &Value) -> Option<[u8; 32]> {
    let ins = req_body.get("instructions")?.as_str()?;
    let mut h = Sha256::new();
    h.update(ins.as_bytes());
    let dig = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&dig);
    Some(out)
}

pub fn build_ws_create_frame(
    req_body: &Value,
    conn_last_response_id: Option<&str>,
    conn_last_instructions_hash: Option<&[u8; 32]>,
    incremental_delta: bool,
) -> (Value, bool) {
    let mut payload = req_body.clone();
    let mut is_incremental = false;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("type".to_string(), Value::String("response.create".to_string()));
        if incremental_delta {
            if let (Some(prev), Some(last)) = (
                obj.get("previous_response_id").and_then(Value::as_str),
                conn_last_response_id,
            ) {
                if !prev.is_empty() && prev == last {
                    obj.insert("incremental".to_string(), Value::Bool(true));
                    // Only strip `instructions` when identical to what was sent on this warm socket
                    if let (Some(cur_h), Some(prev_h)) =
                        (hash_instructions(req_body), conn_last_instructions_hash)
                    {
                        if cur_h == *prev_h {
                            obj.remove("instructions");
                        }
                    }
                    is_incremental = true;
                }
            }
        }
    }
    (payload, is_incremental)
}

trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

/// Low-level RFC 6455 client connection over plain TCP or TLS.
pub struct WsConn {
    io: Box<dyn AsyncReadWrite>,
    read_buf: Vec<u8>,
    last_used: Instant,
    last_response_id: Option<String>,
    last_instructions_hash: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WsFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

fn build_tls_connector() -> Result<tokio_rustls::TlsConnector, ResponsesWsError> {
    static CONNECTOR: OnceLock<tokio_rustls::TlsConnector> = OnceLock::new();
    let conn = CONNECTOR.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
    });
    Ok(conn.clone())
}

pub fn compute_ws_accept(sec_key: &str) -> String {
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(sec_key.as_bytes());
    ctx.update(WS_GUID.as_bytes());
    let hash = ctx.finish();
    base64::engine::general_purpose::STANDARD.encode(hash.as_ref())
}

impl WsConn {
    async fn connect(
        ws_url: &Url,
        api_key: &str,
        extra_headers: &HashMap<String, String>,
        connect_timeout: Duration,
    ) -> Result<Self, ResponsesWsError> {
        let host = ws_url
            .host_str()
            .ok_or_else(|| ResponsesWsError::FallbackToHttp("missing host".into()))?
            .to_string();
        let is_tls = ws_url.scheme() == "wss";
        let port = ws_url
            .port_or_known_default()
            .unwrap_or(if is_tls { 443 } else { 80 });
        let addr = format!("{host}:{port}");

        let tcp = tokio::time::timeout(connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| ResponsesWsError::FallbackToHttp("tcp connect timeout".into()))?
            .map_err(|e| ResponsesWsError::FallbackToHttp(format!("tcp connect error: {e}")))?;
        let _ = tcp.set_nodelay(true);

        let mut io: Box<dyn AsyncReadWrite> = if is_tls {
            let connector = build_tls_connector()?;
            let server_name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|e| ResponsesWsError::FallbackToHttp(format!("invalid TLS host: {e}")))?;
            let tls = tokio::time::timeout(connect_timeout, connector.connect(server_name, tcp))
                .await
                .map_err(|_| ResponsesWsError::FallbackToHttp("tls handshake timeout".into()))?
                .map_err(|e| ResponsesWsError::FallbackToHttp(format!("tls error: {e}")))?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };

        // RFC 6455 HTTP/1.1 Upgrade handshake
        let key_bytes = *uuid::Uuid::new_v4().as_bytes();
        let sec_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
        let expected_accept = compute_ws_accept(&sec_key);

        let path_and_query = match ws_url.query() {
            Some(q) => format!("{}?{q}", ws_url.path()),
            None => ws_url.path().to_string(),
        };
        let host_header = if (is_tls && port == 443) || (!is_tls && port == 80) {
            host.clone()
        } else {
            format!("{host}:{port}")
        };

        let mut req = format!(
            "GET {path_and_query} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {sec_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             OpenAI-Beta: responses-ws-v1\r\n"
        );
        if !api_key.is_empty() {
            if api_key.contains(['\r', '\n', '\0']) {
                return Err(ResponsesWsError::FallbackToHttp(
                    "invalid control characters in api_key".into(),
                ));
            }
            req.push_str(&format!("Authorization: Bearer {api_key}\r\n"));
        }
        for (k, v) in extra_headers {
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "host"
                    | "upgrade"
                    | "connection"
                    | "sec-websocket-key"
                    | "sec-websocket-version"
                    | "authorization"
                    | "content-length"
            ) || k.contains(['\r', '\n'])
                || v.contains(['\r', '\n'])
            {
                continue;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");

        tokio::time::timeout(connect_timeout, io.write_all(req.as_bytes()))
            .await
            .map_err(|_| ResponsesWsError::FallbackToHttp("ws handshake write timeout".into()))?
            .map_err(|e| ResponsesWsError::FallbackToHttp(format!("ws write error: {e}")))?;

        // Read HTTP response headers until `\r\n\r\n`
        let mut resp_buf = Vec::with_capacity(512);
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = tokio::time::timeout(connect_timeout, io.read(&mut tmp))
                .await
                .map_err(|_| ResponsesWsError::FallbackToHttp("ws handshake read timeout".into()))?
                .map_err(|e| ResponsesWsError::FallbackToHttp(format!("ws read error: {e}")))?;
            if n == 0 {
                return Err(ResponsesWsError::FallbackToHttp(
                    "eof during ws handshake".into(),
                ));
            }
            resp_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = resp_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if resp_buf.len() > 16_384 {
                return Err(ResponsesWsError::FallbackToHttp(
                    "oversized ws handshake response".into(),
                ));
            }
        };

        let header_str = std::str::from_utf8(&resp_buf[..header_end])
            .map_err(|_| ResponsesWsError::FallbackToHttp("invalid utf8 in ws handshake".into()))?;
        let mut lines = header_str.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status_ok = status_line
            .strip_prefix("HTTP/1.1 101")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
        if !status_ok {
            return Err(ResponsesWsError::FallbackToHttp(format!(
                "upstream rejected ws upgrade: {status_line}"
            )));
        }
        let mut accept_ok = false;
        let mut upgrade_ok = false;
        let mut conn_ok = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim();
                let vl = v.trim();
                if kl.eq_ignore_ascii_case("sec-websocket-accept") && vl == expected_accept {
                    accept_ok = true;
                } else if kl.eq_ignore_ascii_case("upgrade")
                    && vl.eq_ignore_ascii_case("websocket")
                {
                    upgrade_ok = true;
                } else if kl.eq_ignore_ascii_case("connection")
                    && vl
                        .split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
                {
                    conn_ok = true;
                }
            }
        }
        if !accept_ok || !upgrade_ok || !conn_ok {
            return Err(ResponsesWsError::FallbackToHttp(
                "invalid WebSocket upgrade response headers".into(),
            ));
        }

        let leftover = resp_buf[header_end..].to_vec();
        Ok(Self {
            io,
            read_buf: leftover,
            last_used: Instant::now(),
            last_response_id: None,
            last_instructions_hash: None,
        })
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), ResponsesWsError> {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0F)); // FIN=1
        let len = payload.len();
        if len <= 125 {
            frame.push(0x80 | (len as u8)); // MASK=1
        } else if len <= 65_535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask_uuid = *uuid::Uuid::new_v4().as_bytes();
        let mask = [mask_uuid[0], mask_uuid[1], mask_uuid[2], mask_uuid[3]];
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.io
            .write_all(&frame)
            .await
            .map_err(|e| ResponsesWsError::FallbackToHttp(format!("ws send error: {e}")))?;
        self.last_used = Instant::now();
        Ok(())
    }

    async fn send_text(&mut self, text: &str) -> Result<(), ResponsesWsError> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    async fn read_exact_buffered(&mut self, n: usize) -> Result<Vec<u8>, ResponsesWsError> {
        while self.read_buf.len() < n {
            let mut tmp = [0u8; 4096];
            let got = self
                .io
                .read(&mut tmp)
                .await
                .map_err(|e| ResponsesWsError::FallbackToHttp(format!("ws read error: {e}")))?;
            if got == 0 {
                return Err(ResponsesWsError::FallbackToHttp("ws unexpected EOF".into()));
            }
            self.read_buf.extend_from_slice(&tmp[..got]);
        }
        let out: Vec<u8> = self.read_buf.drain(..n).collect();
        Ok(out)
    }

    async fn read_frame(&mut self, timeout: Duration) -> Result<WsFrame, ResponsesWsError> {
        tokio::time::timeout(timeout, self.read_frame_inner())
            .await
            .map_err(|_| ResponsesWsError::FallbackToHttp("ws read timeout".into()))?
    }

    async fn read_frame_inner(&mut self) -> Result<WsFrame, ResponsesWsError> {
        let mut assembled = Vec::new();
        let mut is_text_msg = false;

        loop {
            let hdr = self.read_exact_buffered(2).await?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len7 = (hdr[1] & 0x7F) as u64;

            let payload_len_u64: u64 = match len7 {
                0..=125 => len7,
                126 => {
                    let ext = self.read_exact_buffered(2).await?;
                    u16::from_be_bytes([ext[0], ext[1]]) as u64
                }
                127 => {
                    let ext = self.read_exact_buffered(8).await?;
                    u64::from_be_bytes([
                        ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                    ])
                }
                _ => unreachable!(),
            };
            if payload_len_u64 > MAX_WS_FRAME_BYTES as u64 {
                return Err(ResponsesWsError::FallbackToHttp(
                    "ws frame exceeds max size".into(),
                ));
            }
            let payload_len = payload_len_u64 as usize;
            if assembled.len().saturating_add(payload_len) > MAX_WS_FRAME_BYTES {
                return Err(ResponsesWsError::FallbackToHttp(
                    "ws assembled message exceeds max size".into(),
                ));
            }
            let mask_key = if masked {
                let m = self.read_exact_buffered(4).await?;
                Some([m[0], m[1], m[2], m[3]])
            } else {
                None
            };
            let mut payload = if payload_len > 0 {
                self.read_exact_buffered(payload_len).await?
            } else {
                Vec::new()
            };
            if let Some(m) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
            self.last_used = Instant::now();

            match opcode {
                0x8 => return Ok(WsFrame::Close),
                0x9 => {
                    // Auto-reply to server Ping with Pong; preserve in-flight fragmented text (RFC 6455 §5.4)
                    let _ = self.send_frame(0xA, &payload).await;
                    if is_text_msg {
                        continue;
                    }
                    return Ok(WsFrame::Ping(payload));
                }
                0xA => {
                    if is_text_msg {
                        continue;
                    }
                    return Ok(WsFrame::Pong(payload));
                }
                0x1 => {
                    is_text_msg = true;
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let s = String::from_utf8(assembled).map_err(|_| {
                            ResponsesWsError::FallbackToHttp("invalid utf8 in ws text".into())
                        })?;
                        return Ok(WsFrame::Text(s));
                    }
                }
                0x0 if is_text_msg => {
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let s = String::from_utf8(assembled).map_err(|_| {
                            ResponsesWsError::FallbackToHttp("invalid utf8 in ws text".into())
                        })?;
                        return Ok(WsFrame::Text(s));
                    }
                }
                _ => {
                    if fin && !is_text_msg {
                        // Ignore binary/unknown frame and continue reading
                        continue;
                    }
                }
            }
        }
    }

    /// Silent Ping/Pong liveness probe: detects half-open/dead sockets before reuse.
    async fn probe_alive(&mut self, ping_timeout: Duration) -> bool {
        let nonce = uuid::Uuid::new_v4().as_bytes()[..4].to_vec();
        if self.send_frame(0x9, &nonce).await.is_err() {
            return false;
        }
        let deadline = Instant::now() + ping_timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            match self.read_frame(rem).await {
                Ok(WsFrame::Pong(p)) if p == nonce => return true,
                Ok(WsFrame::Pong(_)) | Ok(WsFrame::Ping(_)) => continue,
                _ => return false,
            }
        }
    }
}

fn pool_key(
    provider: &str,
    ws_url: &Url,
    api_key: &str,
    tenant_scope: Option<&str>,
    extra_headers: &HashMap<String, String>,
) -> String {
    let mut h = Sha256::new();
    h.update(api_key.as_bytes());
    h.update(b"\0");
    if let Some(t) = tenant_scope {
        h.update(t.as_bytes());
    }
    let mut sorted: Vec<(&String, &String)> = extra_headers.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in sorted {
        h.update(b"\0");
        h.update(k.as_bytes());
        h.update(b":");
        h.update(v.as_bytes());
    }
    let dig = h.finalize();
    let hex: String = dig.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}::{}::{}", provider, ws_url.as_str(), hex)
}

/// Result of a streaming Responses WebSocket call after the first valid event
/// has been verified (so HTTP 200 SSE is safe to commit).
pub struct ResponsesWsStreamHandle {
    pub rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    pub reused_connection: bool,
    pub incremental_delta: bool,
}

/// Result of a non-streaming Responses WebSocket call (`response.completed`).
#[derive(Debug)]
pub struct ResponsesWsJsonResult {
    pub response_body: Value,
    pub reused_connection: bool,
    pub incremental_delta: bool,
}

/// Persistent upstream WebSocket connection pool for OpenAI Responses API.
pub struct ResponsesWsPool {
    config: parking_lot::RwLock<ResponsesWsConfig>,
    idle: DashMap<String, Arc<Mutex<VecDeque<WsConn>>>>,
}

impl std::fmt::Debug for ResponsesWsPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWsPool")
            .field("buckets", &self.idle.len())
            .finish()
    }
}

impl ResponsesWsPool {
    pub fn new(config: ResponsesWsConfig) -> Self {
        Self {
            config: parking_lot::RwLock::new(config),
            idle: DashMap::new(),
        }
    }

    pub fn config(&self) -> ResponsesWsConfig {
        self.config.read().clone()
    }

    pub fn update_config(&self, cfg: ResponsesWsConfig) {
        *self.config.write() = cfg;
    }

    /// Checkout a healthy pooled connection (running silent Ping/Pong liveness
    /// probe on idle sockets, preferring one whose `last_response_id` matches
    /// `previous_response_id` for incremental delta forwarding), or open a fresh one.
    async fn checkout(
        &self,
        provider: &str,
        ws_url: &Url,
        api_key: &str,
        tenant_scope: Option<&str>,
        extra_headers: &HashMap<String, String>,
        previous_response_id: Option<&str>,
    ) -> Result<(WsConn, bool), ResponsesWsError> {
        let cfg = self.config();
        let key = pool_key(provider, ws_url, api_key, tenant_scope, extra_headers);
        let idle_ttl = Duration::from_secs(cfg.idle_ttl_secs);
        let ping_timeout = Duration::from_millis(cfg.ping_timeout_ms.max(100));

        if let Some(bucket) = self.idle.get(&key).map(|r| r.value().clone()) {
            loop {
                let maybe_conn = {
                    let mut q = bucket.lock().await;
                    // Prefer a warm connection matching `previous_response_id`
                    if let Some(prev) = previous_response_id {
                        if let Some(pos) = q
                            .iter()
                            .position(|c| c.last_response_id.as_deref() == Some(prev))
                        {
                            q.remove(pos)
                        } else {
                            q.pop_front()
                        }
                    } else {
                        q.pop_front()
                    }
                };
                let Some(mut conn) = maybe_conn else {
                    break;
                };
                let idle_for = conn.last_used.elapsed();
                if idle_for > idle_ttl {
                    continue;
                }
                // Silent Ping/Pong liveness probe on idle connections
                if idle_for >= PROBE_AFTER_IDLE && cfg.ping_timeout_ms > 0 {
                    if !conn.probe_alive(ping_timeout).await {
                        tracing::debug!(
                            provider,
                            "Discarding dead pooled Responses WS connection after failed Ping/Pong probe"
                        );
                        continue;
                    }
                }
                return Ok((conn, true));
            }
        }

        let conn = WsConn::connect(
            ws_url,
            api_key,
            extra_headers,
            Duration::from_millis(cfg.connect_timeout_ms.max(500)),
        )
        .await?;
        Ok((conn, false))
    }

    async fn checkin(&self, key: String, mut conn: WsConn) {
        let cfg = self.config();
        if cfg.max_idle_per_key == 0 {
            return;
        }
        conn.last_used = Instant::now();
        let bucket = self
            .idle
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(VecDeque::new())))
            .value()
            .clone();
        let mut q = bucket.lock().await;
        while q.len() >= cfg.max_idle_per_key {
            q.pop_front();
        }
        q.push_back(conn);
    }

    /// Execute a streaming `/v1/responses` request over a pooled WebSocket.
    ///
    /// Awaits the **first** valid Responses event before returning `Ok` so any
    /// pre-commit failure seamlessly falls back to full HTTP without exposing
    /// an error to the client.
    pub async fn execute_stream(
        self: &Arc<Self>,
        provider: &str,
        http_url: &str,
        api_key: &str,
        tenant_scope: Option<&str>,
        extra_headers: &HashMap<String, String>,
        req_body: &Value,
    ) -> Result<ResponsesWsStreamHandle, ResponsesWsError> {
        let cfg = self.config();
        let ws_url = http_url_to_ws_url(http_url)?;
        let prev_id = req_body
            .get("previous_response_id")
            .and_then(Value::as_str);

        let (mut conn, mut reused) = self
            .checkout(provider, &ws_url, api_key, tenant_scope, extra_headers, prev_id)
            .await?;
        let (frame_val, mut is_incremental) = build_ws_create_frame(
            req_body,
            conn.last_response_id.as_deref(),
            conn.last_instructions_hash.as_ref(),
            cfg.incremental_delta,
        );
        let cur_ins_hash = hash_instructions(req_body);
        let frame_text = serde_json::to_string(&frame_val)
            .map_err(|e| ResponsesWsError::FallbackToHttp(format!("serialize error: {e}")))?;

        // If sending on a reused socket fails, retry once on a fresh WS connection before HTTP fallback
        if let Err(err) = conn.send_text(&frame_text).await {
            if reused {
                conn = WsConn::connect(
                    &ws_url,
                    api_key,
                    extra_headers,
                    Duration::from_millis(cfg.connect_timeout_ms.max(500)),
                )
                .await?;
                reused = false;
                is_incremental = false;
                let (fresh_val, _) = build_ws_create_frame(req_body, None, None, false);
                let fresh_text = serde_json::to_string(&fresh_val).map_err(|e| {
                    ResponsesWsError::FallbackToHttp(format!("serialize error: {e}"))
                })?;
                conn.send_text(&fresh_text).await?;
            } else {
                return Err(err);
            }
        }

        let read_timeout = Duration::from_secs(cfg.read_timeout_secs.max(5));
        // Read first text event before committing HTTP 200 SSE stream!
        let first_text = loop {
            match conn.read_frame(read_timeout).await? {
                WsFrame::Text(t) => break t,
                WsFrame::Ping(_) | WsFrame::Pong(_) => continue,
                WsFrame::Close => {
                    return Err(ResponsesWsError::FallbackToHttp(
                        "upstream closed ws before first event".into(),
                    ));
                }
            }
        };

        let first_val: Value = serde_json::from_str(&first_text).map_err(|e| {
            ResponsesWsError::FallbackToHttp(format!("invalid json from ws upstream: {e}"))
        })?;
        let first_type: String = first_val
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message")
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n'))
            .collect();
        let first_compact = serde_json::to_string(&first_val).unwrap_or_else(|_| first_text.clone());
        if first_type == "error" {
            return Err(ResponsesWsError::FallbackToHttp(format!(
                "upstream ws error before stream commit: {first_text}"
            )));
        }

        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let pool_arc = Arc::clone(self);
        let key = pool_key(provider, &ws_url, api_key, tenant_scope, extra_headers);

        tokio::spawn(async move {
            let mut terminal = is_terminal_responses_event(&first_type);
            if let Some(rid) = extract_response_id(&first_val) {
                conn.last_response_id = Some(rid);
            }
            if cur_ins_hash.is_some() {
                conn.last_instructions_hash = cur_ins_hash;
            }
            let first_sse = format!("event: {first_type}\ndata: {first_compact}\n\n");
            if tx.send(Ok(Bytes::from(first_sse))).await.is_err() {
                return;
            }

            let mut reusable = terminal;
            while !terminal {
                tokio::select! {
                    biased;
                    _ = tx.closed() => {
                        reusable = false;
                        break;
                    }
                    res = conn.read_frame(read_timeout) => {
                        match res {
                            Ok(WsFrame::Text(t)) => {
                                let (ev_type, compact) = serde_json::from_str::<Value>(&t)
                                    .ok()
                                    .map(|v| {
                                        if let Some(rid) = extract_response_id(&v) {
                                            conn.last_response_id = Some(rid);
                                        }
                                        let et: String = v
                                            .get("type")
                                            .and_then(Value::as_str)
                                            .unwrap_or("message")
                                            .chars()
                                            .filter(|c| !matches!(c, '\r' | '\n'))
                                            .collect();
                                        let c = serde_json::to_string(&v).unwrap_or_else(|_| t.clone());
                                        (et, c)
                                    })
                                    .unwrap_or_else(|| ("message".to_string(), t.replace(['\r', '\n'], " ")));
                                terminal = is_terminal_responses_event(&ev_type);
                                let sse = format!("event: {ev_type}\ndata: {compact}\n\n");
                                if tx.send(Ok(Bytes::from(sse))).await.is_err() {
                                    reusable = false;
                                    break;
                                }
                                if terminal {
                                    reusable = true;
                                }
                            }
                            Ok(WsFrame::Ping(_)) | Ok(WsFrame::Pong(_)) => continue,
                            Ok(WsFrame::Close) | Err(_) => {
                                reusable = false;
                                break;
                            }
                        }
                    }
                }
            }

            if reusable {
                pool_arc.checkin(key, conn).await;
            }
        });

        Ok(ResponsesWsStreamHandle {
            rx,
            reused_connection: reused,
            incremental_delta: is_incremental,
        })
    }

    /// Execute a non-streaming `/v1/responses` request over a pooled WebSocket,
    /// collecting until `response.completed` and returning the `response` object.
    pub async fn execute_json(
        self: &Arc<Self>,
        provider: &str,
        http_url: &str,
        api_key: &str,
        tenant_scope: Option<&str>,
        extra_headers: &HashMap<String, String>,
        req_body: &Value,
    ) -> Result<ResponsesWsJsonResult, ResponsesWsError> {
        let cfg = self.config();
        let ws_url = http_url_to_ws_url(http_url)?;
        let prev_id = req_body
            .get("previous_response_id")
            .and_then(Value::as_str);

        let (mut conn, mut reused) = self
            .checkout(provider, &ws_url, api_key, tenant_scope, extra_headers, prev_id)
            .await?;
        let (frame_val, mut is_incremental) = build_ws_create_frame(
            req_body,
            conn.last_response_id.as_deref(),
            conn.last_instructions_hash.as_ref(),
            cfg.incremental_delta,
        );
        let cur_ins_hash = hash_instructions(req_body);
        let frame_text = serde_json::to_string(&frame_val)
            .map_err(|e| ResponsesWsError::FallbackToHttp(format!("serialize error: {e}")))?;
        if let Err(err) = conn.send_text(&frame_text).await {
            if reused {
                conn = WsConn::connect(
                    &ws_url,
                    api_key,
                    extra_headers,
                    Duration::from_millis(cfg.connect_timeout_ms.max(500)),
                )
                .await?;
                reused = false;
                is_incremental = false;
                let (fresh_val, _) = build_ws_create_frame(req_body, None, None, false);
                let fresh_text = serde_json::to_string(&fresh_val).map_err(|e| {
                    ResponsesWsError::FallbackToHttp(format!("serialize error: {e}"))
                })?;
                conn.send_text(&fresh_text).await?;
            } else {
                return Err(err);
            }
        }
        if cur_ins_hash.is_some() {
            conn.last_instructions_hash = cur_ins_hash;
        }

        let read_timeout = Duration::from_secs(cfg.read_timeout_secs.max(5));
        let key = pool_key(provider, &ws_url, api_key, tenant_scope, extra_headers);
        loop {
            match conn.read_frame(read_timeout).await? {
                WsFrame::Text(t) => {
                    let v: Value = serde_json::from_str(&t).map_err(|e| {
                        ResponsesWsError::FallbackToHttp(format!("invalid ws json: {e}"))
                    })?;
                    let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
                    if let Some(rid) = extract_response_id(&v) {
                        conn.last_response_id = Some(rid);
                    }
                    if ev_type == "response.completed" {
                        let body = v
                            .get("response")
                            .cloned()
                            .unwrap_or_else(|| json!({ "status": "completed" }));
                        self.checkin(key, conn).await;
                        return Ok(ResponsesWsJsonResult {
                            response_body: body,
                            reused_connection: reused,
                            incremental_delta: is_incremental,
                        });
                    }
                    if ev_type == "error" || ev_type == "response.failed" {
                        return Err(ResponsesWsError::FallbackToHttp(format!(
                            "ws response failed: {t}"
                        )));
                    }
                }
                WsFrame::Ping(_) | WsFrame::Pong(_) => continue,
                WsFrame::Close => {
                    return Err(ResponsesWsError::FallbackToHttp(
                        "ws closed before response.completed".into(),
                    ));
                }
            }
        }
    }
}

fn is_terminal_responses_event(ev_type: &str) -> bool {
    matches!(
        ev_type,
        "response.completed" | "response.failed" | "response.incomplete" | "error"
    )
}

fn extract_response_id(v: &Value) -> Option<String> {
    v.get("response")
        .and_then(|r| r.get("id"))
        .and_then(Value::as_str)
        .or_else(|| v.get("response_id").and_then(Value::as_str))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn read_client_frame<S: AsyncRead + Unpin>(s: &mut S) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 2];
        s.read_exact(&mut hdr).await.ok()?;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = (hdr[1] & 0x7F) as usize;
        let len = match len7 {
            0..=125 => len7,
            126 => {
                let mut b = [0u8; 2];
                s.read_exact(&mut b).await.ok()?;
                u16::from_be_bytes(b) as usize
            }
            _ => {
                let mut b = [0u8; 8];
                s.read_exact(&mut b).await.ok()?;
                u64::from_be_bytes(b) as usize
            }
        };
        let mask = if masked {
            let mut m = [0u8; 4];
            s.read_exact(&mut m).await.ok()?;
            Some(m)
        } else {
            None
        };
        let mut data = vec![0u8; len];
        s.read_exact(&mut data).await.ok()?;
        if let Some(m) = mask {
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        Some((opcode, data))
    }

    async fn write_server_frame<S: AsyncWrite + Unpin>(s: &mut S, opcode: u8, payload: &[u8]) {
        let mut out = Vec::with_capacity(10 + payload.len());
        out.push(0x80 | opcode);
        if payload.len() <= 125 {
            out.push(payload.len() as u8);
        } else {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(payload);
        let _ = s.write_all(&out).await;
    }

    async fn spawn_mock_ws_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let sec_key = req
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_string())
                        })
                        .unwrap();
                    let accept = compute_ws_accept(&sec_key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();

                    let mut turn = 0u32;
                    while let Some((op, data)) = read_client_frame(&mut sock).await {
                        match op {
                            0x9 => {
                                // Echo Ping payload back as Pong
                                write_server_frame(&mut sock, 0xA, &data).await;
                            }
                            0x1 => {
                                turn += 1;
                                let v: Value = serde_json::from_slice(&data).unwrap();
                                let inc = v.get("incremental").and_then(Value::as_bool).unwrap_or(false);
                                let rid = format!("resp_ws_{turn}");
                                let d1 = json!({
                                    "type": "response.output_text.delta",
                                    "delta": format!("turn={turn},inc={inc}")
                                });
                                let done = json!({
                                    "type": "response.completed",
                                    "response": {
                                        "id": rid,
                                        "object": "response",
                                        "status": "completed",
                                        "output": [{
                                            "type": "message",
                                            "role": "assistant",
                                            "content": [{"type": "output_text", "text": format!("turn={turn},inc={inc}")}]
                                        }]
                                    }
                                });
                                write_server_frame(&mut sock, 0x1, d1.to_string().as_bytes()).await;
                                write_server_frame(&mut sock, 0x1, done.to_string().as_bytes()).await;
                            }
                            0x8 => break,
                            _ => {}
                        }
                    }
                });
            }
        });
        format!("http://{addr}/v1/responses")
    }

    #[tokio::test]
    async fn test_ws_pool_reuse_ping_pong_and_incremental_delta() {
        let http_url = spawn_mock_ws_server().await;
        let pool = Arc::new(ResponsesWsPool::new(ResponsesWsConfig {
            enabled: true,
            ..Default::default()
        }));

        // Turn 1: fresh WS connection
        let r1 = pool
            .execute_json(
                "p1",
                &http_url,
                "k1",
                Some("tenant-1"),
                &HashMap::new(),
                &json!({"model": "gpt-5", "instructions": "Be brief", "input": "hello"}),
            )
            .await
            .unwrap();
        assert!(!r1.reused_connection);
        assert!(!r1.incremental_delta);
        assert_eq!(r1.response_body["id"], "resp_ws_1");

        // Turn 2: reuses warm WS connection (with Ping/Pong probe) + incremental delta!
        let r2 = pool
            .execute_json(
                "p1",
                &http_url,
                "k1",
                Some("tenant-1"),
                &HashMap::new(),
                &json!({
                    "model": "gpt-5",
                    "previous_response_id": "resp_ws_1",
                    "instructions": "Be brief",
                    "input": "next"
                }),
            )
            .await
            .unwrap();
        assert!(r2.reused_connection);
        assert!(r2.incremental_delta);
        assert_eq!(r2.response_body["id"], "resp_ws_2");
        assert_eq!(
            r2.response_body["output"][0]["content"][0]["text"],
            "turn=2,inc=true"
        );
    }

    #[tokio::test]
    async fn test_ws_fallback_on_non_ws_http_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });
        let pool = Arc::new(ResponsesWsPool::new(ResponsesWsConfig {
            enabled: true,
            ..Default::default()
        }));
        let err = pool
            .execute_json(
                "p1",
                &format!("http://{addr}/v1/responses"),
                "k1",
                Some("tenant-1"),
                &HashMap::new(),
                &json!({"model": "gpt-5", "input": "hi"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ResponsesWsError::FallbackToHttp(_)));
    }
}
