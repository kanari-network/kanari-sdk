// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RPC edge limits and middleware: per-IP rate limiting, client-IP
//! resolution, loopback Host validation, CORS and auth.

use super::*;

use axum::{
    Json,
    extract::{Request, State, connect_info::ConnectInfo},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Instant;
use tower_http::cors::{Any, CorsLayer};

use crate::constants::{
    DEFAULT_RPC_ID, RATE_LIMIT_ERROR_CODE, RATE_LIMIT_MESSAGE, RPC_RATE_LIMIT_PER_WINDOW,
    RPC_RATE_LIMIT_WINDOW, RPC_RATE_LIMITER_MAX_TRACKED_IPS, UNAUTHORIZED_ERROR_CODE,
};

// Per-IP fixed-window request rate limiter. With a zero-fee gas model there is
// no economic spam barrier, so the RPC edge must bound how many requests a
// single source can issue per window independently of transaction economics.
#[derive(Clone, Default)]
pub(crate) struct RpcRateLimiter {
    pub(crate) windows: Arc<Mutex<HashMap<IpAddr, RateWindow>>>,
}

#[derive(Clone, Copy)]
pub(crate) struct RateWindow {
    pub(crate) started_at: Instant,
    pub(crate) request_count: u32,
}

impl RpcRateLimiter {
    pub(crate) fn allow(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut windows = self
            .windows
            .lock()
            // A poisoned limiter must not crash the RPC process. The map is
            // only rate-limit bookkeeping; recovering it keeps the security
            // boundary available and the next request re-establishes a
            // consistent window entry.
            .unwrap_or_else(|e| e.into_inner());
        if windows.len() >= RPC_RATE_LIMITER_MAX_TRACKED_IPS && !windows.contains_key(&ip) {
            // Opportunistically drop expired windows so a long-lived public
            // node does not accumulate one entry per source address forever.
            windows
                .retain(|_, window| now.duration_since(window.started_at) < RPC_RATE_LIMIT_WINDOW);
            // A distributed flood can keep every tracked window active within
            // the same second, so expired-window pruning alone cannot shrink
            // the map. Evict the oldest source so memory stays hard-bounded
            // regardless of how many distinct addresses arrive.
            if windows.len() >= RPC_RATE_LIMITER_MAX_TRACKED_IPS {
                let evict_count = windows.len() - RPC_RATE_LIMITER_MAX_TRACKED_IPS + 1;
                let mut oldest: Vec<(IpAddr, Instant)> =
                    windows.iter().map(|(addr, w)| (*addr, w.started_at)).collect();
                // Only the `evict_count` oldest entries are needed, so a
                // partial selection (O(n)) beats sorting the whole map
                // (O(n log n)) on every request that trips the bound.
                if evict_count < oldest.len() {
                    oldest.select_nth_unstable_by_key(evict_count - 1, |(_, started)| *started);
                    oldest.truncate(evict_count);
                }
                for (addr, _) in oldest {
                    windows.remove(&addr);
                }
            }
        }
        let window = windows.entry(ip).or_insert(RateWindow { started_at: now, request_count: 0 });
        if now.duration_since(window.started_at) >= RPC_RATE_LIMIT_WINDOW {
            *window = RateWindow { started_at: now, request_count: 0 };
        }
        if window.request_count >= RPC_RATE_LIMIT_PER_WINDOW {
            return false;
        }
        window.request_count += 1;
        true
    }
}

/// Pluggable rate-limit backend. The built-in [`RpcRateLimiter`] is
/// per-process in-memory; multi-instance deployments can install a shared
/// backend (e.g. Redis) via `RpcServerState::with_rate_limit_backend`.
pub trait RpcRateLimitBackend: Send + Sync {
    fn allow(&self, ip: IpAddr) -> bool;
}

impl RpcRateLimitBackend for RpcRateLimiter {
    fn allow(&self, ip: IpAddr) -> bool {
        RpcRateLimiter::allow(self, ip)
    }
}

/// Shared file-backed limiter for multi-instance deployments on one host:
/// every `allow()` reloads the persisted window map, applies the exact
/// [`RpcRateLimiter`] algorithm, and writes the map back (same JSON
/// persistence pattern as the sync security state). No silent fallback:
/// a corrupt/unreadable state file denies the request until fixed.
pub struct FileBackedRateLimiter {
    path: std::path::PathBuf,
    lock: Mutex<()>,
}

impl FileBackedRateLimiter {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into(), lock: Mutex::new(()) }
    }

    fn load(&self) -> std::result::Result<RpcRateLimiter, String> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let limiter = RpcRateLimiter::default();
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(limiter),
            Err(e) => return Err(format!("read {}: {e}", self.path.display())),
        };
        let raw: std::collections::BTreeMap<String, (u64, u32)> = serde_json::from_slice(&bytes)
            .map_err(|e| format!("parse {}: {e}", self.path.display()))?;
        let now_sys = SystemTime::now();
        let now_ms =
            now_sys.duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis() as u64;
        let now_inst = Instant::now();
        {
            let mut windows = limiter.windows.lock().unwrap_or_else(|e| e.into_inner());
            for (ip_str, (start_ms, count)) in raw {
                let ip: IpAddr = ip_str.parse().map_err(|e| format!("invalid ip {ip_str}: {e}"))?;
                let elapsed = std::time::Duration::from_millis(now_ms.saturating_sub(start_ms));
                windows.insert(
                    ip,
                    RateWindow {
                        started_at: now_inst.checked_sub(elapsed).unwrap_or(now_inst),
                        request_count: count,
                    },
                );
            }
        }
        Ok(limiter)
    }

    fn store(&self, limiter: &RpcRateLimiter) -> std::result::Result<(), String> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now_sys = SystemTime::now();
        let now_ms =
            now_sys.duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis() as u64;
        let now_inst = Instant::now();
        let windows = limiter.windows.lock().unwrap_or_else(|e| e.into_inner());
        let mut raw = std::collections::BTreeMap::new();
        for (ip, w) in windows.iter() {
            let elapsed_ms = now_inst.duration_since(w.started_at).as_millis() as u64;
            raw.insert(ip.to_string(), (now_ms.saturating_sub(elapsed_ms), w.request_count));
        }
        let bytes = serde_json::to_vec(&raw).map_err(|e| e.to_string())?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&self.path, bytes).map_err(|e| e.to_string())
    }
}

impl RpcRateLimitBackend for FileBackedRateLimiter {
    fn allow(&self, ip: IpAddr) -> bool {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let limiter = match self.load() {
            Ok(l) => l,
            Err(e) => {
                tracing::error!(error = %e, "shared rate limit state unavailable; denying request");
                return false;
            }
        };
        let admitted = limiter.allow(ip);
        if let Err(e) = self.store(&limiter) {
            tracing::error!(error = %e, "shared rate limit persist failed; denying request");
            return false;
        }
        admitted
    }
}

/// `KANARI_RPC_RATE_LIMIT_FILE=<path>` selects the shared file-backed
/// limiter in the anti-spam router. Set-but-empty/unreadable is a startup
/// error (no fallback to per-process counting).
pub(crate) fn file_backed_limiter_from_env() -> Option<std::sync::Arc<FileBackedRateLimiter>> {
    match std::env::var("KANARI_RPC_RATE_LIMIT_FILE") {
        Ok(v) if v.trim().is_empty() => {
            panic!(
                "KANARI_RPC_RATE_LIMIT_FILE is set but empty; unset it to use the in-memory limiter"
            )
        }
        Ok(v) => Some(std::sync::Arc::new(FileBackedRateLimiter::new(v.trim()))),
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => panic!("KANARI_RPC_RATE_LIMIT_FILE is set but unreadable: {e}"),
    }
}

/// Reject requests from a single source that exceed the per-window budget.
/// If connect info is missing (misconfigured proxy / non-SocketAddr service),
/// requests share a single "unknown" bucket so they cannot bypass limits.
pub(crate) fn jsonrpc_error_body(
    id: u64,
    code: i32,
    message: impl Into<String>,
) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": crate::constants::JSONRPC_VERSION,
        "error": { "code": code, "message": message.into() },
        "id": id,
    })
}

/// Client IP honoring `KANARI_RPC_TRUST_PROXY`.
///
/// Shared by the rate limiter and the faucet so both bucket requests
/// identically: two different notions of "client" let a proxy collapse every
/// user into one faucet cooldown bucket.
fn forwarded_client_ip(request: &Request) -> Option<IpAddr> {
    let connect_ip = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    // TLS-served connections carry RpcPeerAddr instead of SocketAddr.
    #[cfg(feature = "tls")]
    let connect_ip = connect_ip.or_else(|| {
        request.extensions().get::<ConnectInfo<crate::rpc_tls::RpcPeerAddr>>().map(|c| c.0.0.ip())
    });
    let trust_proxy = match std::env::var("KANARI_RPC_TRUST_PROXY") {
        Ok(v) => kanari_types::env::parse_bool_flag(v.trim()).unwrap_or_else(|| {
            // A per-request panic would abort the whole node under
            // `panic = abort`; an unparsable flag is treated as disabled.
            tracing::error!("Invalid KANARI_RPC_TRUST_PROXY: {v}; treating as disabled");
            false
        }),
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => {
            tracing::error!("Invalid KANARI_RPC_TRUST_PROXY: {e}; treating as disabled");
            false
        }
    };
    if trust_proxy
        && connect_ip.is_some_and(proxy_peer_is_trusted)
        && let Some(ip) = request
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|header| forwarded_for_address(header, trusted_proxy_hops()))
    {
        return Some(ip);
    }
    connect_ip
}

/// Whether the direct peer may speak for the client via `X-Forwarded-For`.
///
/// `KANARI_RPC_TRUSTED_PROXY_ADDRS` is a comma-separated list of exact proxy
/// addresses. Without it, only loopback peers are trusted: a directly exposed
/// RPC port must never let an arbitrary client choose its rate-limit bucket.
fn proxy_peer_is_trusted(peer: IpAddr) -> bool {
    match std::env::var("KANARI_RPC_TRUSTED_PROXY_ADDRS") {
        Ok(value) if !value.trim().is_empty() => value
            .split(',')
            .filter_map(|entry| entry.trim().parse::<IpAddr>().ok())
            .any(|trusted| trusted == peer),
        _ => peer.is_loopback(),
    }
}

/// Number of reverse proxies in front of this node. Each trusted proxy
/// appends one hop to `X-Forwarded-For`, so the client is that many entries
/// from the right. Defaults to one proxy; values are clamped to a sane range.
fn trusted_proxy_hops() -> usize {
    std::env::var("KANARI_RPC_TRUSTED_PROXY_HOPS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 32)
}

/// Client address from an `X-Forwarded-For` value.
///
/// Each proxy appends the peer address it saw, so the list reads
/// `client, proxy1, proxy2, ...`. Only the right-most entry was written by the
/// proxy directly in front of us; every entry to its left is attacker-supplied
/// (a client can send the header itself). Reading the left-most entry, as this
/// did before, let any client choose its own rate-limit/faucet bucket.
fn forwarded_for_address(header: &str, trusted_proxy_hops: usize) -> Option<IpAddr> {
    let hops: Vec<Option<IpAddr>> = header.split(',').map(parse_forwarded_hop).collect();
    // `trusted_proxy_hops` counts the proxies we operate. One proxy means the
    // right-most hop is the client; two means the second-from-right is.
    // Index the original positions: an unparseable trusted hop must yield
    // None (fall back to the socket peer), never walk further left into
    // client-supplied entries.
    let index_from_right = trusted_proxy_hops.saturating_sub(1);
    let index = hops.len().checked_sub(index_from_right + 1)?;
    hops.get(index).copied().flatten()
}

/// Parse one `X-Forwarded-For` hop, accepting bare addresses as well as the
/// `ip:port` / `[v6]:port` forms some proxies emit.
fn parse_forwarded_hop(hop: &str) -> Option<IpAddr> {
    let hop = hop.trim().trim_matches('"');
    if hop.is_empty() || hop.eq_ignore_ascii_case("unknown") {
        return None;
    }
    if let Ok(ip) = hop.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Some(rest) = hop.strip_prefix('[')
        && let Some((addr, _)) = rest.split_once(']')
        && let Ok(ip) = addr.parse::<IpAddr>()
    {
        return Some(ip);
    }
    hop.rsplit_once(':')
        .filter(|(addr, _)| addr.parse::<IpAddr>().is_ok())
        .map(|(addr, _)| addr.parse::<IpAddr>().expect("checked above"))
}

/// Normalize a client address into the bucket used for rate limiting and
/// faucet cooldowns.
///
/// IPv4 hosts are bucketed per address. IPv6 hosts are bucketed per /64
/// prefix: a single host normally controls its whole /64 and can rotate the
/// interface identifier for free, so per-address buckets let one machine
/// bypass any per-source limit. IPv4-mapped IPv6 addresses use the embedded
/// IPv4 address.
fn client_bucket(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let segments = v6.segments();
                IpAddr::V6(Ipv6Addr::new(
                    segments[0],
                    segments[1],
                    segments[2],
                    segments[3],
                    0,
                    0,
                    0,
                    0,
                ))
            }
        },
    }
}

/// Client IP for limiting/cooldowns. `None` when the peer address is
/// unavailable (no `ConnectInfo` in extensions): callers must deny rather
/// than fall back to a shared bucket (no fallback).
pub(crate) fn client_ip(request: &Request) -> Option<IpAddr> {
    forwarded_client_ip(request).map(client_bucket)
}

pub(crate) async fn rate_limit_by_ip(
    State(limiter): State<std::sync::Arc<dyn RpcRateLimitBackend>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(ip) = client_ip(&request) else {
        // No fallback bucket: an unidentifiable peer cannot be rate limited,
        // so it is rejected (embedded routers must serve via a listener that
        // supplies ConnectInfo).
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(jsonrpc_error_body(
                DEFAULT_RPC_ID,
                RATE_LIMIT_ERROR_CODE,
                "client address unavailable",
            )),
        )
            .into_response();
    };
    if !limiter.allow(ip) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(jsonrpc_error_body(DEFAULT_RPC_ID, RATE_LIMIT_ERROR_CODE, RATE_LIMIT_MESSAGE)),
        )
            .into_response();
    }
    next.run(request).await
}

/// Whether a `Host` header names the local machine (loopback).
pub(crate) fn host_header_is_loopback(host: &str) -> bool {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    // `[v6]:port`
    if let Some(rest) = host.strip_prefix('[')
        && let Some((addr, _)) = rest.split_once(']')
    {
        return addr.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false);
    }
    // `name:port` / `v4:port`
    match host.rsplit_once(':') {
        Some((name, _)) => {
            name.eq_ignore_ascii_case("localhost")
                || name.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
        }
        None => false,
    }
}

/// Reject loopback requests whose `Host` names a non-local origin.
///
/// A web page can resolve its own domain to 127.0.0.1 (DNS rebinding) and then
/// reach a node running on the visitor's machine; the browser attaches
/// `Host: attacker.example`. A client connecting over loopback may therefore
/// only address the node as localhost / 127.0.0.0/8 / ::1 (any port), unless
/// it authenticates with the configured bearer token: a rebinding page cannot
/// read that token, and a local reverse proxy/tunnel (which also connects from
/// loopback) may use an exact Host value in `KANARI_RPC_ALLOWED_HOSTS`.
pub(crate) async fn enforce_loopback_host(
    State(expected): State<Option<Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    let loopback_peer = request_peer_is_loopback(&request);
    if loopback_peer
        && let Some(host) =
            request.headers().get(header::HOST).and_then(|value| value.to_str().ok())
        && !host_header_is_loopback(host)
        && !rpc_host_is_allowlisted(host)
        && !request_has_valid_bearer(&request, expected.as_deref())
    {
        return (StatusCode::FORBIDDEN, "Host header does not name a loopback address")
            .into_response();
    }
    next.run(request).await
}

fn rpc_host_is_allowlisted(host: &str) -> bool {
    std::env::var("KANARI_RPC_ALLOWED_HOSTS")
        .ok()
        .is_some_and(|allowed_hosts| host_is_allowlisted(host, &allowed_hosts))
}

fn host_is_allowlisted(host: &str, allowed_hosts: &str) -> bool {
    let host = host.trim();
    !host.is_empty()
        && allowed_hosts
            .split(',')
            .map(str::trim)
            .any(|allowed| !allowed.is_empty() && allowed.eq_ignore_ascii_case(host))
}

fn request_peer_is_loopback(request: &Request) -> bool {
    // Missing ConnectInfo is treated as loopback: an embedder that forgets
    // `into_make_service_with_connect_info` must not silently lose DNS
    // rebinding protection.
    let peer_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0.ip());
    // TLS serves ConnectInfo<RpcPeerAddr>, not ConnectInfo<SocketAddr>.
    #[cfg(feature = "tls")]
    let peer_ip = peer_ip.or_else(|| {
        request
            .extensions()
            .get::<ConnectInfo<crate::rpc_tls::RpcPeerAddr>>()
            .map(|connect_info| connect_info.0.0.ip())
    });
    peer_ip.is_none_or(|ip| ip.is_loopback())
}

/// Whether the request carries the configured bearer token (constant-time).
/// `false` when no token is configured: then only loopback Hosts are allowed.
fn request_has_valid_bearer(request: &Request, expected: Option<&str>) -> bool {
    bearer_token_is_valid(
        request.headers().get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()),
        expected,
    )
}

/// Check a raw `Authorization` header value against the configured token
/// (constant-time). `false` when no token is configured.
pub(crate) fn bearer_token_is_valid(presented: Option<&str>, expected: Option<&str>) -> bool {
    let (Some(expected), Some(value)) = (expected, presented) else {
        return false;
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && metrics::constant_time_eq(expected.as_bytes(), token.trim().as_bytes())
}

/// JSON-RPC methods that require the bearer token.
///
/// Everything else is public, following Sui's public-fullnode model: reads
/// and signed-transaction submits/builds need no credential, so CLI and app
/// clients work with zero token configuration. The token gates the methods
/// that mint (faucet), dump full state (canonical snapshots), or expose
/// node internals (SMT status). Fail-closed by default: these methods are
/// denied unless `KANARI_RPC_AUTH_TOKEN` is configured and a valid bearer
/// token is presented (no loopback/no-token bypass).
pub(crate) fn is_privileged_rpc(method: &str) -> bool {
    matches!(
        method,
        methods::REQUEST_USD_FAUCET
            | methods::GET_CANONICAL_STATE_SNAPSHOT
            | methods::COMPARE_CANONICAL_STATE_SNAPSHOT
            | methods::GET_SMT_STATUS
    )
}

pub(crate) fn cors_layer() -> CorsLayer {
    match std::env::var("KANARI_RPC_CORS_ORIGIN").ok().as_deref().map(str::trim) {
        // Closed by default: a wildcard would let any website drive a local
        // node from a visitor's browser. Explicit opt-in only.
        None | Some("") | Some("none") | Some("NONE") => CorsLayer::new(),
        Some("*") => CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any),
        Some(origin) => origin.parse::<header::HeaderValue>().map_or_else(
            |error| {
                // Invalid operator configuration must fail closed, not crash
                // the RPC process during layer construction.
                tracing::warn!(
                    origin,
                    %error,
                    "Ignoring invalid KANARI_RPC_CORS_ORIGIN; CORS remains closed"
                );
                CorsLayer::new()
            },
            |value| CorsLayer::new().allow_origin(value).allow_methods(Any).allow_headers(Any),
        ),
    }
}

pub(crate) async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    response
}

/// Reject requests without the configured bearer token.
///
/// Applied only to privileged routes (`/metrics`, `/zklogin/salt`, `/zklogin/pk`);
/// privileged JSON-RPC methods are checked in dispatch via
/// [`is_privileged_rpc`]. Public methods/routes stay open like Sui's
/// public RPC. Fail-closed by default: privileged routes require an
/// explicit `KANARI_RPC_AUTH_TOKEN`; when no token is configured they are
/// denied (not merely loopback-limited) so a forgotten/miswired config does
/// not expose sensitive endpoints.
pub(crate) async fn require_bearer_token(
    State(expected): State<Option<std::sync::Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = expected else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(jsonrpc_error_body(
                DEFAULT_RPC_ID,
                UNAUTHORIZED_ERROR_CODE,
                "Unauthorized: privileged endpoint requires bearer token (set KANARI_RPC_AUTH_TOKEN)",
            )),
        )
            .into_response();
    };
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
        });
    match presented {
        Some(token) if metrics::constant_time_eq(expected.as_bytes(), token.as_bytes()) => {
            next.run(request).await
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(jsonrpc_error_body(
                DEFAULT_RPC_ID,
                UNAUTHORIZED_ERROR_CODE,
                "Unauthorized: missing or invalid bearer token",
            )),
        )
            .into_response(),
    }
}

/// `KANARI_RPC_REQUIRE_AUTH=1` makes every JSON-RPC method require the
/// bearer token (not just privileged ones). Unset = Sui-style public RPC.
/// An invalid value is a startup error, not a silent "off".
pub(crate) fn rpc_require_auth_from_env() -> bool {
    match std::env::var("KANARI_RPC_REQUIRE_AUTH") {
        Ok(v) => kanari_types::env::parse_bool_flag(v.trim())
            .unwrap_or_else(|| panic!("invalid KANARI_RPC_REQUIRE_AUTH: {v}")),
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => panic!("KANARI_RPC_REQUIRE_AUTH is set but unreadable: {e}"),
    }
}

pub(crate) fn rpc_auth_token_from_env() -> Option<std::sync::Arc<str>> {
    // No fallback: a set-but-empty/unreadable token env is a startup
    // misconfiguration, not "no auth configured".
    match std::env::var("KANARI_RPC_AUTH_TOKEN") {
        Ok(token) => {
            let token = token.trim().to_string();
            assert!(
                !token.is_empty(),
                "KANARI_RPC_AUTH_TOKEN is set but empty; unset it to run without a token"
            );
            Some(std::sync::Arc::from(token))
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => panic!("KANARI_RPC_AUTH_TOKEN is set but unreadable: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_backed_limiter_shares_budget_across_instances() {
        // Seed the shared state file directly: the production window is 1s,
        // too short to exhaust by looping through real file IO.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rpc_rate_windows.json");
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_millis() as u64;
        let seeded = serde_json::json!({ ip.to_string(): [now_ms, RPC_RATE_LIMIT_PER_WINDOW] });
        std::fs::write(&path, serde_json::to_vec(&seeded).expect("seed json")).expect("seed file");

        let first = FileBackedRateLimiter::new(&path);
        assert!(!first.allow(ip), "exhausted shared budget must deny in any instance");
        let other: IpAddr = "203.0.113.8".parse().unwrap();
        assert!(first.allow(other), "a different source still has budget");
    }

    #[test]
    fn forwarded_for_uses_the_hop_appended_by_the_nearest_proxy() {
        // A client can forge the left-most entries; the proxy in front of us
        // appends the address it actually saw, which is the right-most one.
        assert_eq!(
            forwarded_for_address("203.0.113.9, 10.0.0.1", 1),
            Some("10.0.0.1".parse().unwrap())
        );
        assert_eq!(forwarded_for_address("198.51.100.7", 1), Some("198.51.100.7".parse().unwrap()));
        assert_eq!(
            forwarded_for_address("evil, 2001:db8::1", 1),
            Some("2001:db8::1".parse().unwrap())
        );
    }

    #[test]
    fn forwarded_for_skips_every_trusted_proxy_hop() {
        // client, proxy1, proxy2 with two proxies in front of the node.
        assert_eq!(
            forwarded_for_address("203.0.113.9, 10.0.0.1, 10.0.0.2", 2),
            Some("10.0.0.1".parse().unwrap())
        );
        assert_eq!(
            forwarded_for_address("203.0.113.9, 10.0.0.1, 10.0.0.2", 3),
            Some("203.0.113.9".parse().unwrap())
        );
        // More trusted hops than entries: do not invent an address.
        assert_eq!(forwarded_for_address("203.0.113.9", 2), None);
    }

    #[test]
    fn forwarded_for_accepts_port_forms_and_skips_unknown_hops() {
        // The trusted (right-most) hop is unparseable: do not fall back to a
        // client-supplied entry further left.
        assert_eq!(forwarded_for_address("203.0.113.9:443, unknown", 1), None);
        assert_eq!(
            forwarded_for_address("203.0.113.9:443, unknown", 2),
            Some("203.0.113.9".parse().unwrap())
        );
        assert_eq!(
            forwarded_for_address("203.0.113.9, [2001:db8::1]:8443", 1),
            Some("2001:db8::1".parse().unwrap())
        );
        assert_eq!(forwarded_for_address("unknown", 1), None);
        assert_eq!(forwarded_for_address("", 1), None);
        assert_eq!(forwarded_for_address("not-an-ip", 1), None);
    }

    #[test]
    fn ipv6_clients_are_bucketed_by_slash_64() {
        // Rotating the interface identifier inside one /64 must not escape
        // the rate limit or faucet cooldown.
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff:ffff:ffff:ffff".parse().unwrap();
        assert_eq!(client_bucket(a), client_bucket(b));
        assert_eq!(client_bucket(a), "2001:db8:1:2::".parse::<IpAddr>().unwrap());

        // A different /64 is a different bucket.
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_ne!(client_bucket(a), client_bucket(c));
    }

    #[test]
    fn loopback_host_check_accepts_only_local_names() {
        for ok in
            ["localhost", "localhost:3000", "127.0.0.1", "127.0.0.1:8080", "[::1]:8080", "::1"]
        {
            assert!(host_header_is_loopback(ok), "{ok} should be loopback");
        }
        for bad in
            ["evil.example", "evil.example:8080", "192.0.2.1", "[2001:db8::1]:80", "0.0.0.0:3000"]
        {
            assert!(!host_header_is_loopback(bad), "{bad} must not be loopback");
        }
    }

    #[test]
    fn request_peer_detection_uses_transport_connect_info() {
        let mut request = Request::new(axum::body::Body::empty());
        assert!(request_peer_is_loopback(&request), "missing peer info must fail closed");

        let peer: SocketAddr = "192.168.1.25:54321".parse().unwrap();
        #[cfg(feature = "tls")]
        request.extensions_mut().insert(ConnectInfo(crate::rpc_tls::RpcPeerAddr(peer)));
        #[cfg(not(feature = "tls"))]
        request.extensions_mut().insert(ConnectInfo(peer));

        assert!(!request_peer_is_loopback(&request), "LAN peers must not be treated as loopback");
    }

    #[test]
    fn host_allowlist_requires_an_exact_configured_host() {
        assert!(host_is_allowlisted(
            "rpc-node4.kanarinetwork.site",
            "other.example, rpc-node4.kanarinetwork.site"
        ));
        assert!(host_is_allowlisted(
            "RPC-NODE4.KANARINETWORK.SITE",
            "rpc-node4.kanarinetwork.site"
        ));
        assert!(!host_is_allowlisted(
            "attacker.rpc-node4.kanarinetwork.site",
            "rpc-node4.kanarinetwork.site"
        ));
        assert!(!host_is_allowlisted("rpc-node4.kanarinetwork.site", "*.kanarinetwork.site"));
        assert!(!host_is_allowlisted("", "rpc-node4.kanarinetwork.site"));
    }

    #[test]
    fn ipv4_and_mapped_ipv4_share_one_bucket() {
        let v4: IpAddr = "192.0.2.10".parse().unwrap();
        assert_eq!(client_bucket(v4), v4);
        let mapped: IpAddr = "::ffff:192.0.2.10".parse().unwrap();
        assert_eq!(client_bucket(mapped), v4);
    }
}
