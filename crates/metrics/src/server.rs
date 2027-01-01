// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Built-in HTTP server for exposing metrics.
//!
//! Security policy:
//! - Authentication is REQUIRED by default, including on loopback. The only
//!   exception is an explicit `allow_anonymous_on_loopback = true` on a
//!   loopback bind. Tokens must be at least 16 characters (startup fails otherwise).
//! - Bearer token comparison is constant-time.
//! - Per-client-IP rate limiting: in-memory fixed window by default
//!   (`rate_limit` req/s, `0` disables), or a shared custom backend via
//!   `HttpServerConfig::rate_limit_backend` (e.g. Redis) for multi-instance setups.
//! - Responses carry `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.

#![cfg(feature = "http-server")]

use crate::config::{HttpServerConfig, RateLimiterBackend};
use crate::error::MetricsError;
use crate::global;
use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tower::limit::ConcurrencyLimitLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::timeout::TimeoutLayer;

const MIN_TOKEN_LEN: usize = 16;
const MAX_TRACKED_IPS: usize = 10_000;

/// Default per-process fixed-window limiter (1s window per client IP).
pub struct InMemoryRateLimiter {
    limit_per_sec: u32,
    windows: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl InMemoryRateLimiter {
    pub fn new(limit_per_sec: u32) -> Self {
        Self { limit_per_sec, windows: Mutex::new(HashMap::new()) }
    }
}

impl RateLimiterBackend for InMemoryRateLimiter {
    fn allow(&self, ip: IpAddr) -> bool {
        if self.limit_per_sec == 0 {
            return true;
        }
        let now = Instant::now();
        let mut windows = self.windows.lock().unwrap_or_else(|p| p.into_inner());
        if windows.len() > MAX_TRACKED_IPS {
            windows.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(1));
        }
        let entry = windows.entry(ip).or_insert((now, 0));
        if now.duration_since(entry.0) >= Duration::from_secs(1) {
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        entry.1 <= self.limit_per_sec
    }
}

#[derive(Clone)]
struct AppState {
    auth_token: Option<Arc<String>>,
    previous_auth_tokens: Arc<Vec<String>>,
    require_auth: bool,
    limiter: Arc<dyn RateLimiterBackend>,
}

/// Validate server config; returns `require_auth`.
/// Fails closed: authentication is required unless the operator explicitly
/// opted into anonymous loopback access.
pub fn validate_config(config: &HttpServerConfig) -> Result<bool, MetricsError> {
    match (&config.tls_cert_path, &config.tls_key_path) {
        (None, None) => {}
        (Some(_), Some(_)) => {
            #[cfg(not(feature = "tls"))]
            return Err(MetricsError::HttpServer(
                "tls_cert_path/tls_key_path set but the `tls` feature is not enabled".to_string(),
            ));
        }
        _ => {
            return Err(MetricsError::HttpServer(
                "tls_cert_path and tls_key_path must be set together".to_string(),
            ));
        }
    }
    if config.tls_client_ca_path.is_some() {
        if config.tls_cert_path.is_none() || config.tls_key_path.is_none() {
            return Err(MetricsError::HttpServer(
                "tls_client_ca_path requires tls_cert_path and tls_key_path".to_string(),
            ));
        }
        #[cfg(not(feature = "tls"))]
        return Err(MetricsError::HttpServer(
            "tls_client_ca_path set but the `tls` feature is not enabled".to_string(),
        ));
    }
    if config.tls_client_crl_path.is_some() && config.tls_client_ca_path.is_none() {
        return Err(MetricsError::HttpServer(
            "tls_client_crl_path requires tls_client_ca_path".to_string(),
        ));
    }
    for token in &config.previous_auth_tokens {
        if token.len() < MIN_TOKEN_LEN {
            return Err(MetricsError::HttpServer(format!(
                "previous_auth_tokens entries too short: minimum {MIN_TOKEN_LEN} characters required"
            )));
        }
    }
    if let Some(token) = &config.auth_token {
        if token.len() < MIN_TOKEN_LEN {
            return Err(MetricsError::HttpServer(format!(
                "auth_token too short: minimum {MIN_TOKEN_LEN} characters required"
            )));
        }
        return Ok(true);
    }
    if !config.previous_auth_tokens.is_empty() {
        return Err(MetricsError::HttpServer(
            "previous_auth_tokens set without a current auth_token".to_string(),
        ));
    }
    if config.allow_anonymous_on_loopback && config.addr.ip().is_loopback() {
        return Ok(false);
    }
    Err(MetricsError::HttpServer(
        "refusing to start metrics server without auth_token \
         (set auth_token >= 16 chars, or allow_anonymous_on_loopback for a loopback bind)"
            .to_string(),
    ))
}

/// Constant-time byte comparison (length difference is folded in).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

fn token_valid(state: &AppState, provided: Option<&str>) -> bool {
    if !state.require_auth {
        return true;
    }
    let Some(provided) = provided else { return false };
    // Check current AND all previous tokens without early exit, so timing
    // does not reveal which credential (if any) matched.
    let mut ok = false;
    if let Some(expected) = &state.auth_token {
        ok |= constant_time_eq(provided.as_bytes(), expected.as_bytes());
    }
    for previous in state.previous_auth_tokens.iter() {
        ok |= constant_time_eq(provided.as_bytes(), previous.as_bytes());
    }
    ok
}

async fn guard(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<PeerAddr>,
    req: Request,
    next: Next,
) -> Response {
    if !state.limiter.allow(addr.0.ip()) {
        // Never log credentials; client IP + outcome only.
        tracing::warn!(client_ip = %addr.0.ip(), "metrics request rate-limited");
        return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
    }

    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if !token_valid(&state, provided) {
        tracing::warn!(client_ip = %addr.0.ip(), "metrics request unauthorized");
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// Start the built-in HTTP metrics server.
///
/// This server exposes:
/// - `GET /metrics` - Prometheus metrics endpoint
/// - `GET /health` - Health check endpoint (if enabled)
pub async fn start_http_server(config: HttpServerConfig) -> Result<(), MetricsError> {
    let require_auth = validate_config(&config)?;

    let limiter: Arc<dyn RateLimiterBackend> = match &config.rate_limit_backend {
        Some(backend) => backend.clone(),
        None => Arc::new(InMemoryRateLimiter::new(config.rate_limit)),
    };
    let state = AppState {
        auth_token: config.auth_token.as_ref().map(|t| Arc::new(t.clone())),
        previous_auth_tokens: Arc::new(config.previous_auth_tokens.clone()),
        require_auth,
        limiter,
    };

    let mut app = Router::new().route("/metrics", get(metrics_handler));

    if config.enable_health {
        app = app.route("/health", get(health_handler));
    }

    // Guard last: axum applies the layer to routes registered so far.
    app = app.layer(middleware::from_fn_with_state(state.clone(), guard));

    // Outermost protections: bound concurrent work (expensive renders) and
    // cut off slow/stalled requests.
    if config.max_concurrent_requests > 0 {
        app = app.layer(ConcurrencyLimitLayer::new(config.max_concurrent_requests));
    }
    if config.request_timeout_secs > 0 {
        app = app.layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(config.request_timeout_secs),
        ));
    }

    if config.enable_cors {
        // Read-only, credential-less CORS. Auth (when configured) still applies:
        // CORS only controls browser read access, it is not an auth mechanism.
        app = app.layer(CorsLayer::new().allow_origin(Any).allow_methods([Method::GET]));
    }

    let listener = TcpListener::bind(config.addr)
        .await
        .map_err(|e| MetricsError::HttpServer(e.to_string()))?;

    tracing::info!(addr = %config.addr, auth = require_auth, "starting metrics HTTP server");

    #[cfg(feature = "tls")]
    if let (Some(cert_path), Some(key_path)) = (&config.tls_cert_path, &config.tls_key_path) {
        let acceptor = build_tls_acceptor(
            cert_path,
            key_path,
            config.tls_client_ca_path.as_deref(),
            config.tls_client_crl_path.as_deref(),
        )?;
        let mut reload_paths = vec![cert_path.clone(), key_path.clone()];
        if let Some(ca) = &config.tls_client_ca_path {
            reload_paths.push(ca.clone());
        }
        if let Some(crl) = &config.tls_client_crl_path {
            reload_paths.push(crl.clone());
        }
        let tls_listener = TlsListener {
            inner: listener,
            acceptor,
            cert_path: cert_path.clone(),
            key_path: key_path.clone(),
            client_ca_path: config.tls_client_ca_path.clone(),
            client_crl_path: config.tls_client_crl_path.clone(),
            last_mtime: newest_mtime(&reload_paths),
            reload_paths,
        };
        return axum::serve(tls_listener, app.into_make_service_with_connect_info::<PeerAddr>())
            .await
            .map_err(|e| MetricsError::HttpServer(e.to_string()));
    }

    axum::serve(listener, app.into_make_service_with_connect_info::<PeerAddr>())
        .await
        .map_err(|e| MetricsError::HttpServer(e.to_string()))
}

#[cfg(feature = "tls")]
fn base64_decode(input: &str) -> Result<Vec<u8>, MetricsError> {
    fn val(b: u8) -> Result<u32, MetricsError> {
        match b {
            b'A'..=b'Z' => Ok((b - b'A') as u32),
            b'a'..=b'z' => Ok((b - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((b - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(MetricsError::HttpServer("invalid base64 in PEM file".to_string())),
        }
    }
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(cleaned.len() * 3 / 4);
    for chunk in cleaned.chunks(4) {
        let mut vals = [0u32; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = val(b)?;
            }
        }
        let n = ((vals[0] << 18) | (vals[1] << 12) | (vals[2] << 6) | vals[3]).to_be_bytes();
        out.extend_from_slice(&n[1..4 - pad.min(3)]);
    }
    Ok(out)
}

#[cfg(feature = "tls")]
fn parse_pem_blocks(pem: &str) -> Result<Vec<(String, Vec<u8>)>, MetricsError> {
    use rustls::pki_types::PrivateKeyDer;
    let _ = std::marker::PhantomData::<PrivateKeyDer<'_>>;
    let mut blocks = Vec::new();
    let mut rest = pem;
    loop {
        let Some(begin) = rest.find("-----BEGIN ") else { break };
        let after_begin = &rest[begin + "-----BEGIN ".len()..];
        let Some(end_dashes) = after_begin.find("-----") else {
            return Err(MetricsError::HttpServer("malformed PEM file".to_string()));
        };
        let label = after_begin[..end_dashes].trim().to_string();
        let body_start = end_dashes + 5;
        let Some(end_marker) = after_begin[body_start..].find("-----END ") else {
            return Err(MetricsError::HttpServer("malformed PEM file".to_string()));
        };
        let body = &after_begin[body_start..body_start + end_marker];
        // Strip any PEM headers (e.g. traditional "Proc-Type:") before decoding.
        let body = body.lines().filter(|line| !line.contains(':')).collect::<Vec<_>>().join("\n");
        blocks.push((label, base64_decode(&body)?));
        rest = &after_begin[body_start + end_marker..];
    }
    Ok(blocks)
}

#[cfg(feature = "tls")]
fn build_tls_acceptor(
    cert_path: &std::path::Path,
    key_path: &std::path::Path,
    client_ca_path: Option<&std::path::Path>,
    client_crl_path: Option<&std::path::Path>,
) -> Result<tokio_rustls::TlsAcceptor, MetricsError> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::sync::Arc;

    let cert_pem = std::fs::read_to_string(cert_path)
        .map_err(|e| MetricsError::HttpServer(format!("reading TLS cert: {e}")))?;
    let key_pem = std::fs::read_to_string(key_path)
        .map_err(|e| MetricsError::HttpServer(format!("reading TLS key: {e}")))?;

    let certs: Vec<CertificateDer<'static>> = parse_pem_blocks(&cert_pem)?
        .into_iter()
        .filter(|(label, _)| label == "CERTIFICATE")
        .map(|(_, der)| CertificateDer::from(der))
        .collect();
    if certs.is_empty() {
        return Err(MetricsError::HttpServer("no CERTIFICATE blocks in TLS cert file".to_string()));
    }

    let mut key_der: Option<PrivateKeyDer<'static>> = None;
    for (label, der) in parse_pem_blocks(&key_pem)? {
        if label.ends_with("PRIVATE KEY") {
            key_der = Some(match label.as_str() {
                "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(der.into()),
                "EC PRIVATE KEY" => PrivateKeyDer::Sec1(der.into()),
                _ => PrivateKeyDer::Pkcs8(der.into()),
            });
            break;
        }
    }
    let key = key_der.ok_or_else(|| {
        MetricsError::HttpServer("no PRIVATE KEY block in TLS key file".to_string())
    })?;

    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| MetricsError::HttpServer(format!("invalid TLS config: {e}")))?;

    let builder = match client_ca_path {
        Some(ca_path) => {
            let ca_pem = std::fs::read_to_string(ca_path)
                .map_err(|e| MetricsError::HttpServer(format!("reading TLS client CA: {e}")))?;
            let mut roots = rustls::RootCertStore::empty();
            for (label, der) in parse_pem_blocks(&ca_pem)? {
                if label == "CERTIFICATE" {
                    roots
                        .add(CertificateDer::from(der))
                        .map_err(|e| MetricsError::HttpServer(format!("invalid CA cert: {e}")))?;
                }
            }
            if roots.is_empty() {
                return Err(MetricsError::HttpServer(
                    "no CERTIFICATE blocks in TLS client CA file".to_string(),
                ));
            }
            let mut verifier_builder =
                rustls::server::WebPkiClientVerifier::builder_with_provider(roots.into(), provider);
            if let Some(crl_path) = client_crl_path {
                let crl_pem = std::fs::read_to_string(crl_path).map_err(|e| {
                    MetricsError::HttpServer(format!("reading TLS client CRL: {e}"))
                })?;
                let crls: Vec<rustls::pki_types::CertificateRevocationListDer<'static>> =
                    parse_pem_blocks(&crl_pem)?
                        .into_iter()
                        .filter(|(label, _)| label == "X509 CRL")
                        .map(|(_, der)| rustls::pki_types::CertificateRevocationListDer::from(der))
                        .collect();
                if crls.is_empty() {
                    return Err(MetricsError::HttpServer(
                        "no X509 CRL blocks in TLS client CRL file".to_string(),
                    ));
                }
                verifier_builder = verifier_builder.with_crls(crls);
            }
            let verifier = verifier_builder
                .build()
                .map_err(|e| MetricsError::HttpServer(format!("invalid client CA: {e}")))?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };

    let config = builder
        .with_single_cert(certs, key)
        .map_err(|e| MetricsError::HttpServer(format!("invalid TLS config: {e}")))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

#[cfg(feature = "tls")]
fn newest_mtime(paths: &[std::path::PathBuf]) -> Option<std::time::SystemTime> {
    paths.iter().filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()).max()
}

#[cfg(feature = "tls")]
fn acceptor_needs_reload(
    paths: &[std::path::PathBuf],
    last: Option<std::time::SystemTime>,
) -> bool {
    match (last, newest_mtime(paths)) {
        (Some(last), Some(newest)) => newest > last,
        _ => false,
    }
}

#[cfg(feature = "tls")]
type TcpListenerStream = tokio::net::TcpStream;

#[cfg(feature = "tls")]
struct TlsListener {
    inner: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    cert_path: std::path::PathBuf,
    key_path: std::path::PathBuf,
    client_ca_path: Option<std::path::PathBuf>,
    client_crl_path: Option<std::path::PathBuf>,
    reload_paths: Vec<std::path::PathBuf>,
    last_mtime: Option<std::time::SystemTime>,
}

/// Peer address carried through `ConnectInfo` for both plain and TLS listeners.
/// A local newtype (foreign `std::net::SocketAddr` cannot implement axum's
/// `Connected` trait under the orphan rule).
#[derive(Debug, Clone, Copy)]
pub struct PeerAddr(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TcpListener>>
    for PeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, TcpListener>) -> Self {
        PeerAddr(*stream.remote_addr())
    }
}

#[cfg(feature = "tls")]
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TlsListener>>
    for PeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, TlsListener>) -> Self {
        *stream.remote_addr()
    }
}

#[cfg(feature = "tls")]
impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<TcpListenerStream>;
    type Addr = PeerAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Hot-reload cert/key/CA when files change on disk (rotation without
        // restart). A failed reload keeps serving the previous acceptor.
        if acceptor_needs_reload(&self.reload_paths, self.last_mtime) {
            match build_tls_acceptor(
                &self.cert_path,
                &self.key_path,
                self.client_ca_path.as_deref(),
                self.client_crl_path.as_deref(),
            ) {
                Ok(acceptor) => {
                    tracing::info!("reloaded TLS certificate/key");
                    self.acceptor = acceptor;
                    self.last_mtime = newest_mtime(&self.reload_paths);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "TLS reload failed; keeping previous certificate");
                }
            }
        }
        loop {
            let (stream, addr) = match self.inner.accept().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "TLS listener accept error");
                    continue;
                }
            };
            match self.acceptor.accept(stream).await {
                Ok(tls) => return (tls, PeerAddr(addr)),
                Err(e) => {
                    tracing::warn!(error = %e, client_ip = %addr.ip(), "TLS handshake failed");
                    continue;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr().map(PeerAddr)
    }
}

async fn metrics_handler() -> impl IntoResponse {
    let output = global::render_safe();
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], output)
}

async fn health_handler() -> impl IntoResponse {
    let health = global().health_check();
    let status = match health.status {
        crate::health::HealthStatusLevel::Healthy => StatusCode::OK,
        crate::health::HealthStatusLevel::Warning => StatusCode::OK,
        crate::health::HealthStatusLevel::Critical => StatusCode::SERVICE_UNAVAILABLE,
    };
    (
        status,
        format!(
            "status={:?} metrics={} series={}/{}",
            health.status, health.total_metrics, health.total_series, health.max_series
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(token: Option<&str>, require_auth: bool, limit: u32) -> AppState {
        AppState {
            auth_token: token.map(|t| Arc::new(t.to_string())),
            previous_auth_tokens: Arc::new(Vec::new()),
            require_auth,
            limiter: Arc::new(InMemoryRateLimiter::new(limit)),
        }
    }

    #[test]
    fn token_rotation_accepts_previous_and_current() {
        let mut st = test_state(Some("current-token-1234"), true, 0);
        st.previous_auth_tokens = Arc::new(vec!["previous-token-12".to_string()]);
        assert!(token_valid(&st, Some("current-token-1234")));
        assert!(token_valid(&st, Some("previous-token-12")));
        assert!(!token_valid(&st, Some("wrong-token-123456")));
        assert!(!token_valid(&st, None));
    }

    #[test]
    fn validate_config_rejects_short_previous_token_and_orphan_previous() {
        let mut config = HttpServerConfig::default();
        config.auth_token = Some("0123456789abcdef".to_string());
        config.previous_auth_tokens = vec!["short".to_string()];
        assert!(validate_config(&config).is_err());

        let mut orphan = HttpServerConfig::default();
        orphan.previous_auth_tokens = vec!["0123456789abcdef".to_string()];
        assert!(validate_config(&orphan).is_err());
    }

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"secret-token-1234", b"secret-token-1234"));
        assert!(!constant_time_eq(b"secret-token-1234", b"secret-token-1235"));
        assert!(!constant_time_eq(b"short", b"much-longer-value"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn token_valid_requires_match_when_required() {
        let st = test_state(Some("0123456789abcdef"), true, 0);
        assert!(token_valid(&st, Some("0123456789abcdef")));
        assert!(!token_valid(&st, Some("0123456789abcdeg")));
        assert!(!token_valid(&st, None));
    }

    #[test]
    fn token_valid_allows_anonymous_when_not_required() {
        let st = test_state(None, false, 0);
        assert!(token_valid(&st, None));
        assert!(token_valid(&st, Some("anything")));
    }

    #[test]
    fn rate_limiter_blocks_after_limit() {
        let limiter = InMemoryRateLimiter::new(2);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(limiter.allow(ip));
        assert!(limiter.allow(ip));
        assert!(!limiter.allow(ip));
        // A different IP has its own window.
        let other: IpAddr = "127.0.0.2".parse().unwrap();
        assert!(limiter.allow(other));
    }

    #[test]
    fn rate_limiter_zero_disables() {
        let limiter = InMemoryRateLimiter::new(0);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..100 {
            assert!(limiter.allow(ip));
        }
    }

    #[tokio::test]
    async fn non_loopback_without_token_is_refused() {
        let config = HttpServerConfig {
            addr: "0.0.0.0:0".parse().unwrap(),
            auth_token: None,
            ..Default::default()
        };
        let err = start_http_server(config).await.unwrap_err();
        assert!(matches!(err, MetricsError::HttpServer(_)), "got: {err:?}");
    }

    #[test]
    fn default_config_bounds_timeout_and_concurrency() {
        let config = HttpServerConfig::default();
        assert!(config.request_timeout_secs > 0);
        assert!(config.max_concurrent_requests > 0);
        assert!(!config.allow_anonymous_on_loopback);
        assert!(config.addr.ip().is_loopback());
    }

    #[test]
    fn validate_config_requires_auth_by_default_even_on_loopback() {
        let config = HttpServerConfig::default();
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn validate_config_allows_anonymous_only_when_opted_in_on_loopback() {
        let mut config = HttpServerConfig::default();
        config.allow_anonymous_on_loopback = true;
        assert_eq!(validate_config(&config).unwrap(), false);

        // The opt-in never applies to non-loopback binds.
        config.addr = "0.0.0.0:9090".parse().unwrap();
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn validate_config_with_token_requires_auth() {
        let mut config = HttpServerConfig::default();
        config.auth_token = Some("0123456789abcdef".to_string());
        assert_eq!(validate_config(&config).unwrap(), true);
    }

    #[test]
    fn custom_rate_limit_backend_is_pluggable() {
        struct DenyAll;
        impl RateLimiterBackend for DenyAll {
            fn allow(&self, _ip: IpAddr) -> bool {
                false
            }
        }
        let backend: Arc<dyn RateLimiterBackend> = Arc::new(DenyAll);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(!backend.allow(ip));

        // And it can be carried in the config.
        let config = HttpServerConfig { rate_limit_backend: Some(backend), ..Default::default() };
        assert!(config.rate_limit_backend.is_some());
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn tls_server_serves_authenticated_metrics_and_rejects_anonymous() {
        use std::sync::Arc as StdArc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = HttpServerConfig {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            auth_token: Some("0123456789abcdef".to_string()),
            tls_cert_path: Some(manifest.join("tests/fixtures/tls_server_cert.pem")),
            tls_key_path: Some(manifest.join("tests/fixtures/tls_server_key.pem")),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let _ = start_http_server(config).await;
        });

        // Client trusting the fixture cert.
        #[allow(deprecated)]
        let provider = StdArc::new(rustls::crypto::ring::default_provider());
        let cert_pem =
            std::fs::read_to_string(manifest.join("tests/fixtures/tls_ca_cert.pem")).unwrap();
        let cert_der = parse_pem_blocks(&cert_pem).unwrap()[0].1.clone();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls::pki_types::CertificateDer::from(cert_der)).unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(StdArc::new(client_config));
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        async fn roundtrip(
            connector: &tokio_rustls::TlsConnector,
            server_name: &rustls::pki_types::ServerName<'static>,
            port: u16,
            auth_header: Option<&str>,
        ) -> Option<String> {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
            let mut tls = connector.connect(server_name.clone(), stream).await.ok()?;
            let auth =
                auth_header.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
            let request = format!(
                "GET /metrics HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
            );
            tls.write_all(request.as_bytes()).await.ok()?;
            let mut response = String::new();
            tls.read_to_string(&mut response).await.ok()?;
            Some(response)
        }

        // Wait for the server to start accepting.
        let mut response = String::new();
        for _ in 0..50 {
            match roundtrip(&connector, &server_name, port, Some("0123456789abcdef")).await {
                Some(ok) if ok.contains("200") => {
                    response = ok;
                    break;
                }
                _ => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            }
        }
        assert!(response.contains("200 OK"), "authenticated TLS scrape failed:\n{response}");

        let anonymous = roundtrip(&connector, &server_name, port, None).await.unwrap_or_default();
        assert!(anonymous.contains("401"), "anonymous TLS scrape must be 401:\n{anonymous}");

        server.abort();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn tls_reload_detection_uses_newest_mtime() {
        let dir =
            std::env::temp_dir().join(format!("kanari-metrics-reload-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cert.pem");
        std::fs::write(&file, "x").unwrap();
        let paths = vec![file.clone()];
        let first = newest_mtime(&paths);
        assert!(first.is_some());
        assert!(!acceptor_needs_reload(&paths, first));
        // Touch into the future relative to `first` by rewriting after a tick.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&file, "y").unwrap();
        assert!(acceptor_needs_reload(&paths, first));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn mtls_requires_client_certificate() {
        use std::sync::Arc as StdArc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let config = HttpServerConfig {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            auth_token: Some("0123456789abcdef".to_string()),
            tls_cert_path: Some(manifest.join("tests/fixtures/tls_server_cert.pem")),
            tls_key_path: Some(manifest.join("tests/fixtures/tls_server_key.pem")),
            tls_client_ca_path: Some(manifest.join("tests/fixtures/tls_ca_cert.pem")),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let _ = start_http_server(config).await;
        });

        #[allow(deprecated)]
        let provider = StdArc::new(rustls::crypto::ring::default_provider());
        let ca_pem =
            std::fs::read_to_string(manifest.join("tests/fixtures/tls_ca_cert.pem")).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        for (_, der) in parse_pem_blocks(&ca_pem).unwrap() {
            roots.add(rustls::pki_types::CertificateDer::from(der)).unwrap();
        }
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        // Client WITHOUT a certificate: handshake must fail.
        let anon_config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        let anon_connector = tokio_rustls::TlsConnector::from(StdArc::new(anon_config));

        // Client WITH a CA-signed certificate.
        let client_cert_pem =
            std::fs::read_to_string(manifest.join("tests/fixtures/tls_client_cert.pem")).unwrap();
        let client_key_pem =
            std::fs::read_to_string(manifest.join("tests/fixtures/tls_client_key.pem")).unwrap();
        let client_certs: Vec<_> = parse_pem_blocks(&client_cert_pem)
            .unwrap()
            .into_iter()
            .map(|(_, der)| rustls::pki_types::CertificateDer::from(der))
            .collect();
        let client_key = parse_pem_blocks(&client_key_pem)
            .unwrap()
            .into_iter()
            .find(|(label, _)| label.ends_with("PRIVATE KEY"))
            .map(|(_, der)| rustls::pki_types::PrivateKeyDer::Pkcs8(der.into()))
            .unwrap();
        let mtls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(client_certs, client_key)
            .unwrap();
        let mtls_connector = tokio_rustls::TlsConnector::from(StdArc::new(mtls_config));

        async fn try_scrape(
            connector: &tokio_rustls::TlsConnector,
            server_name: &rustls::pki_types::ServerName<'static>,
            port: u16,
        ) -> Option<String> {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
            let mut tls = connector.connect(server_name.clone(), stream).await.ok()?;
            tls.write_all(
                b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer 0123456789abcdef\r\nConnection: close\r\n\r\n",
            )
            .await
            .ok()?;
            let mut response = String::new();
            tls.read_to_string(&mut response).await.ok()?;
            Some(response)
        }

        // Wait until the mTLS client can scrape.
        let mut response = None;
        for _ in 0..50 {
            if let Some(ok) = try_scrape(&mtls_connector, &server_name, port).await {
                if ok.contains("200") {
                    response = Some(ok);
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(response.is_some(), "mTLS client with certificate must scrape (200)");

        // Without a client certificate the handshake itself must fail.
        let anonymous = try_scrape(&anon_connector, &server_name, port).await;
        assert!(anonymous.is_none(), "client without certificate must fail handshake");

        server.abort();
    }

    #[tokio::test]
    async fn plain_http_loopback_anonymous_opt_in_serves_metrics() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let config = HttpServerConfig {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            auth_token: None,
            allow_anonymous_on_loopback: true,
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let _ = start_http_server(config).await;
        });

        let mut response = String::new();
        for _ in 0..50 {
            let attempt = async {
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
                stream
                    .write_all(
                        b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .ok()?;
                let mut buf = String::new();
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    stream.read_to_string(&mut buf),
                )
                .await;
                match read {
                    Ok(Ok(_)) => Some(buf),
                    _ => None,
                }
            };
            if let Some(ok) = attempt.await {
                if ok.contains("200") {
                    response = ok;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(response.contains("200 OK"), "plain loopback scrape failed:\n{response}");
        server.abort();
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn tls_hot_reload_serves_rotated_certificate() {
        use std::sync::Arc as StdArc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fixture = |name: &str| manifest.join("tests/fixtures").join(name);
        let dir = std::env::temp_dir()
            .join(format!("kanari-metrics-tls-reload-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::copy(fixture("tls_server_cert.pem"), &cert_path).unwrap();
        std::fs::copy(fixture("tls_server_key.pem"), &key_path).unwrap();

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let config = HttpServerConfig {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            auth_token: Some("0123456789abcdef".to_string()),
            tls_cert_path: Some(cert_path.clone()),
            tls_key_path: Some(key_path.clone()),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let _ = start_http_server(config).await;
        });

        #[allow(deprecated)]
        let provider = StdArc::new(rustls::crypto::ring::default_provider());
        let ca_pem = std::fs::read_to_string(fixture("tls_ca_cert.pem")).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        for (_, der) in parse_pem_blocks(&ca_pem).unwrap() {
            roots.add(rustls::pki_types::CertificateDer::from(der)).unwrap();
        }
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(StdArc::new(client_config));
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        async fn scrape_peer(
            connector: &tokio_rustls::TlsConnector,
            server_name: &rustls::pki_types::ServerName<'static>,
            port: u16,
        ) -> Option<(String, Vec<u8>)> {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
            let mut tls = connector.connect(server_name.clone(), stream).await.ok()?;
            let peer_der = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first().map(|c| c.as_ref().to_vec()))?;
            tls.write_all(
                b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer 0123456789abcdef\r\nConnection: close\r\n\r\n",
            )
            .await
            .ok()?;
            let mut response = String::new();
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tls.read_to_string(&mut response),
            )
            .await;
            match read {
                Ok(Ok(_)) => Some((response, peer_der)),
                _ => None,
            }
        }

        let der_of = |name: &str| {
            parse_pem_blocks(&std::fs::read_to_string(fixture(name)).unwrap()).unwrap()[0].1.clone()
        };
        let cert1 = der_of("tls_server_cert.pem");
        let cert2 = der_of("tls_server_cert2.pem");

        // Initial scrape serves cert set 1.
        let mut peer = Vec::new();
        for _ in 0..50 {
            if let Some((resp, der)) = scrape_peer(&connector, &server_name, port).await {
                if resp.contains("200") {
                    peer = der;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(peer, cert1, "initial scrape must present cert set 1");

        // Rotate files on disk; next connection must present cert set 2.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        std::fs::copy(fixture("tls_server_cert2.pem"), &cert_path).unwrap();
        std::fs::copy(fixture("tls_server_key2.pem"), &key_path).unwrap();

        let mut peer_after = Vec::new();
        for _ in 0..50 {
            if let Some((resp, der)) = scrape_peer(&connector, &server_name, port).await {
                if resp.contains("200") {
                    peer_after = der;
                    if peer_after == cert2 {
                        break;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(peer_after, cert2, "rotated scrape must present cert set 2");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn mtls_revoked_client_certificate_is_rejected() {
        use std::sync::Arc as StdArc;

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fixture = |name: &str| manifest.join("tests/fixtures").join(name);
        let config = HttpServerConfig {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            auth_token: Some("0123456789abcdef".to_string()),
            tls_cert_path: Some(fixture("tls_server_cert.pem")),
            tls_key_path: Some(fixture("tls_server_key.pem")),
            tls_client_ca_path: Some(fixture("tls_ca_cert.pem")),
            tls_client_crl_path: Some(fixture("tls_client_crl.pem")),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let _ = start_http_server(config).await;
        });

        #[allow(deprecated)]
        let provider = StdArc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        for (_, der) in
            parse_pem_blocks(&std::fs::read_to_string(fixture("tls_ca_cert.pem")).unwrap()).unwrap()
        {
            roots.add(rustls::pki_types::CertificateDer::from(der)).unwrap();
        }
        let client_certs: Vec<_> =
            parse_pem_blocks(&std::fs::read_to_string(fixture("tls_client_cert.pem")).unwrap())
                .unwrap()
                .into_iter()
                .map(|(_, der)| rustls::pki_types::CertificateDer::from(der))
                .collect();
        let client_key =
            parse_pem_blocks(&std::fs::read_to_string(fixture("tls_client_key.pem")).unwrap())
                .unwrap()
                .into_iter()
                .find(|(label, _)| label.ends_with("PRIVATE KEY"))
                .map(|(_, der)| rustls::pki_types::PrivateKeyDer::Pkcs8(der.into()))
                .unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(client_certs, client_key)
            .unwrap();
        let connector = tokio_rustls::TlsConnector::from(StdArc::new(client_config));
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();

        // The fixture client certificate is revoked by tls_client_crl.pem.
        // TLS 1.3 lets the client's connect() complete before the server
        // finishes validating the client cert, so judge by the HTTP outcome:
        // a revoked client must never obtain a 200 response.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut rejected = false;
        for _ in 0..20 {
            // Connection refused = server not listening yet: keep waiting.
            let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            };
            // Server is accepting: a revoked cert must not yield a 200.
            let attempt = async {
                let mut tls = connector.connect(server_name.clone(), stream).await.ok()?;
                tls.write_all(
                    b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer 0123456789abcdef\r\nConnection: close\r\n\r\n",
                )
                .await
                .ok()?;
                let mut response = String::new();
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    tls.read_to_string(&mut response),
                )
                .await;
                match read {
                    Ok(Ok(_)) => Some(response),
                    _ => None,
                }
            };
            match tokio::time::timeout(std::time::Duration::from_secs(5), attempt).await {
                Ok(Some(response)) => {
                    assert!(
                        !response.contains("200"),
                        "revoked client must not scrape:\n{response}"
                    );
                    rejected = true;
                }
                // Handshake/read failure after a successful TCP connect:
                // the server rejected the revoked certificate.
                Ok(None) => {
                    rejected = true;
                }
                Err(_) => {
                    rejected = true;
                }
            }
            break;
        }
        assert!(rejected, "revoked client certificate must not obtain metrics");

        server.abort();
    }

    #[test]
    fn validate_config_rejects_crl_without_ca_and_tls_paths_without_feature() {
        let mut config =
            HttpServerConfig { tls_client_crl_path: Some("crl.pem".into()), ..Default::default() };
        assert!(validate_config(&config).is_err());

        config.tls_client_ca_path = Some("ca.pem".into());
        config.tls_cert_path = Some("cert.pem".into());
        config.tls_key_path = Some("key.pem".into());
        // With the `tls` feature this validates fine (no auth token set and
        // no anonymous opt-in, so it must still fail on auth grounds);
        // without the feature it must fail for the TLS reason. Either way: Err.
        assert!(validate_config(&config).is_err());
    }

    #[tokio::test]
    async fn short_token_is_refused() {
        let config = HttpServerConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            auth_token: Some("short".to_string()),
            ..Default::default()
        };
        let err = start_http_server(config).await.unwrap_err();
        assert!(matches!(err, MetricsError::HttpServer(_)), "got: {err:?}");
    }
}
