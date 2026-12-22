// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::rpc_runtime::{VM_RPC_PERMIT, is_vm_heavy_rpc, run_rpc_dispatch};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State, connect_info::ConnectInfo},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use kanari_types::{GAS_MODEL, GasConfig, effective_gas_price};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tower_http::cors::{Any, CorsLayer};
use tower_http::{limit::RequestBodyLimitLayer, timeout::TimeoutLayer};
use tracing::{debug, info};

use crate::constants::{
    DEFAULT_RPC_ID, JSON_MEDIA_TYPE, MAX_RPC_BODY_BYTES, MAX_ZKLOGIN_PK_BYTES,
    RATE_LIMIT_ERROR_CODE, RATE_LIMIT_MESSAGE, RPC_CONCURRENCY_LIMIT, RPC_RATE_LIMIT_PER_WINDOW,
    RPC_RATE_LIMIT_WINDOW, RPC_RATE_LIMITER_MAX_TRACKED_IPS, RPC_ROUTE_METRICS, RPC_ROUTE_ROOT,
    RPC_ROUTE_RPC, RPC_ROUTE_ZKLOGIN_PK, RPC_ROUTE_ZKLOGIN_SALT, RPC_TIMEOUT_SECS,
    UNAUTHORIZED_ERROR_CODE,
};

use crate::{
    balance::{
        handle_get_fungible_asset, handle_get_fungible_asset_holders, handle_get_owner,
        handle_get_owner_balances, handle_get_token_balance, handle_list_tokens,
    },
    block::{
        handle_compare_canonical_state_snapshot, handle_get_block, handle_get_block_height,
        handle_get_canonical_state_snapshot, handle_get_full_block, handle_get_smt_status,
        handle_get_stats,
    },
    krc_1155::{handle_get_krc1155_token_type, handle_get_owned_krc1155_balances},
    module::{
        handle_get_account_packages, handle_get_module, handle_get_object,
        handle_get_object_by_ref, handle_get_objects, handle_get_objects_by_type,
        handle_get_owned_objects, handle_list_modules, handle_verify_module,
    },
    nft::{handle_get_nfts_by_collection, handle_get_owned_nfts, handle_list_collections},
    transaction::{
        faucet::{handle_faucet_usd_status, handle_request_usd_faucet},
        handle_build_call_function, handle_build_krc1155_transfer,
        handle_build_native_coin_consolidation, handle_build_native_transfer,
        handle_build_nft_transfer, handle_build_programmable_transaction,
        handle_build_publish_module, handle_build_publish_package, handle_build_token_transfer,
        handle_call_function, handle_dry_run_programmable_transaction,
        handle_get_fungible_asset_transactions, handle_get_transaction, handle_publish_module,
        handle_publish_package, handle_submit_object_transfer,
        handle_submit_programmable_transaction, handle_view_function,
    },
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
            .unwrap_or_else(|e| panic!("invariant violated: rpc rate limiter lock poisoned: {e}"));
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
                let mut oldest: Vec<(IpAddr, Instant)> =
                    windows.iter().map(|(addr, w)| (*addr, w.started_at)).collect();
                oldest.sort_by_key(|(_, t)| *t);
                let evict_count = windows.len() - RPC_RATE_LIMITER_MAX_TRACKED_IPS + 1;
                for (addr, _) in oldest.into_iter().take(evict_count) {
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

/// Reject requests from a single source that exceed the per-window budget.
/// If connect info is missing (misconfigured proxy / non-SocketAddr service),
/// requests share a single "unknown" bucket so they cannot bypass limits.
fn jsonrpc_error_body(id: u64, code: i32, message: impl Into<String>) -> serde_json::Value {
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
    let connect_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0.ip());
    let trust_proxy = match std::env::var("KANARI_RPC_TRUST_PROXY") {
        Ok(v) => kanari_types::env::parse_bool_flag(v.trim())
            .unwrap_or_else(|| panic!("Invalid KANARI_RPC_TRUST_PROXY: {v}")),
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => panic!("Invalid KANARI_RPC_TRUST_PROXY: {e}"),
    };
    if trust_proxy
        && let Some(ip) = request
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
    {
        return Some(ip);
    }
    connect_ip
}

fn client_ip(request: &Request) -> IpAddr {
    forwarded_client_ip(request).unwrap_or_else(|| IpAddr::from([0, 0, 0, 0]))
}

async fn rate_limit_by_ip(
    State(limiter): State<RpcRateLimiter>,
    request: Request,
    next: Next,
) -> Response {
    let ip = client_ip(&request);
    if !limiter.allow(ip) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(jsonrpc_error_body(DEFAULT_RPC_ID, RATE_LIMIT_ERROR_CODE, RATE_LIMIT_MESSAGE)),
        )
            .into_response();
    }
    next.run(request).await
}

fn cors_layer() -> CorsLayer {
    match std::env::var("KANARI_RPC_CORS_ORIGIN").ok().as_deref().map(str::trim) {
        // Closed by default: a wildcard would let any website drive a local
        // node from a visitor's browser. Explicit opt-in only.
        None | Some("") | Some("none") | Some("NONE") => CorsLayer::new(),
        Some("*") => CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any),
        Some(origin) => {
            let value: header::HeaderValue = origin
                .parse()
                .unwrap_or_else(|_| panic!("Invalid KANARI_RPC_CORS_ORIGIN: {origin}"));
            CorsLayer::new().allow_origin(value).allow_methods(Any).allow_headers(Any)
        }
    }
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    response
}

/// Constant-time token comparison: a byte-by-byte early exit would leak the
/// token prefix through response timing.
fn tokens_equal(expected: &[u8], presented: &[u8]) -> bool {
    if expected.len() != presented.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(presented) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Reject requests without the configured bearer token.
///
/// With `KANARI_RPC_AUTH_TOKEN` unset the layer is a no-op: exposure to
/// non-loopback interfaces is already gated by [`ensure_rpc_bind_safe`].
async fn require_bearer_token(
    State(expected): State<Option<std::sync::Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = expected else {
        return next.run(request).await;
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
        Some(token) if tokens_equal(expected.as_bytes(), token.as_bytes()) => {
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

fn rpc_auth_token_from_env() -> Option<std::sync::Arc<str>> {
    std::env::var("KANARI_RPC_AUTH_TOKEN")
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .map(std::sync::Arc::from)
}

/// Create RPC server router
pub fn create_router(state: RpcServerState) -> Router {
    create_router_with_auth_token(state, rpc_auth_token_from_env())
}

/// Create the router with an explicit bearer token (tests) instead of
/// reading `KANARI_RPC_AUTH_TOKEN`.
pub fn create_router_with_auth_token(
    state: RpcServerState,
    auth_token: Option<std::sync::Arc<str>>,
) -> Router {
    let cors = cors_layer();

    Router::new()
        .route(RPC_ROUTE_ROOT, post(handle_rpc))
        .route(RPC_ROUTE_RPC, post(handle_rpc))
        .route(RPC_ROUTE_METRICS, get(handle_metrics))
        .route(RPC_ROUTE_ZKLOGIN_PK, get(handle_zklogin_pk))
        .route(RPC_ROUTE_ZKLOGIN_SALT, post(handle_zklogin_salt))
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn_with_state(auth_token, require_bearer_token))
        .layer(RequestBodyLimitLayer::new(MAX_RPC_BODY_BYTES))
        .layer(tower::limit::ConcurrencyLimitLayer::new(RPC_CONCURRENCY_LIMIT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(RPC_TIMEOUT_SECS),
        ))
        .layer(cors)
        .with_state(state)
}

/// Create the RPC router with per-IP rate limiting enabled. Production servers
/// should use this entry point: with a zero-fee gas model there is no economic
/// spam barrier, so request volume must be bounded at the network edge. Tests
/// keep using [`create_router`] so bursty unit tests are not throttled.
pub fn create_router_with_anti_spam(state: RpcServerState) -> Router {
    create_router_with_anti_spam_and_auth_token(state, rpc_auth_token_from_env())
}

/// [`create_router_with_anti_spam`] with an explicit bearer token (tests).
pub fn create_router_with_anti_spam_and_auth_token(
    state: RpcServerState,
    auth_token: Option<std::sync::Arc<str>>,
) -> Router {
    create_router_with_auth_token(state, auth_token)
        .layer(middleware::from_fn_with_state(RpcRateLimiter::default(), rate_limit_by_ip))
}

/// Handle RPC request
async fn handle_rpc(State(state): State<RpcServerState>, req: Request) -> impl IntoResponse {
    // Read the client IP straight from the request extensions: `Option<T>`
    // extractors are not supported for `ConnectInfo` in axum 0.8, and a
    // required `ConnectInfo` extractor would 500 every router-level test that
    // posts without connect info.
    let client_ip = forwarded_client_ip(&req).map(|ip| ip.to_string());
    let is_json =
        req.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(
            |value| {
                value.split(';').next().is_some_and(|media_type| {
                    media_type.trim().eq_ignore_ascii_case(JSON_MEDIA_TYPE)
                })
            },
        );
    if !is_json {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(jsonrpc_error_body(
                DEFAULT_RPC_ID,
                RpcError::parse_error("Content-Type must be application/json").code,
                "Content-Type must be application/json",
            )),
        )
            .into_response();
    }
    let body = match to_bytes(req.into_body(), MAX_RPC_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(jsonrpc_error_body(
                    DEFAULT_RPC_ID,
                    RpcError::parse_error(format!("Unable to read request body: {error}")).code,
                    format!("Unable to read request body: {error}"),
                )),
            )
                .into_response();
        }
    };
    let request =
        match run_rpc_dispatch(async move { serde_json::from_slice::<RpcRequest>(&body) }).await {
            Ok(Ok(request)) => request,
            Ok(Err(error)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(jsonrpc_error_body(
                        DEFAULT_RPC_ID,
                        RpcError::parse_error(format!("Invalid JSON-RPC request: {error}")).code,
                        format!("Invalid JSON-RPC request: {error}"),
                    )),
                )
                    .into_response();
            }
            Err(error) => {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(internal_error_response(0, error)))
                    .into_response();
            }
        };
    debug!("RPC request: method={}, id={}", request.method, request.id);

    let request_id = request.id;
    let is_vm_heavy = is_vm_heavy_rpc(&request.method);
    let dispatch = async move {
        // Hold the VM permit for the duration of the work, not of the HTTP
        // handler: a timed-out request keeps running in the blocking pool and
        // must keep accounting for its slot.
        let _vm_permit = if is_vm_heavy {
            match VM_RPC_PERMIT.try_acquire() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    return invalid_params_response(
                        request.id,
                        crate::constants::VM_RPC_CAPACITY_ERROR,
                    );
                }
            }
        } else {
            None
        };
        // Dispatch the request to the appropriate handler based on the method name
        match request.method.as_str() {
            // Account & Balance
            methods::GET_OWNER => handle_get_owner(&state, &request).await,
            methods::GET_TOKEN_BALANCE => handle_get_token_balance(&state, &request).await,
            methods::LIST_TOKENS => handle_list_tokens(&state, &request).await,
            methods::GET_OWNER_BALANCES => handle_get_owner_balances(&state, &request).await,
            methods::GET_FUNGIBLE_ASSET => handle_get_fungible_asset(&state, &request).await,
            methods::GET_FUNGIBLE_ASSET_HOLDERS => {
                handle_get_fungible_asset_holders(&state, &request).await
            }
            methods::GET_FUNGIBLE_ASSET_TRANSACTIONS => {
                handle_get_fungible_asset_transactions(&state, &request).await
            }

            // Blocks & Transactions
            methods::GET_BLOCK => handle_get_block(&state, &request).await,
            methods::GET_FULL_BLOCK => handle_get_full_block(&state, &request).await,
            methods::GET_TRANSACTION => handle_get_transaction(&state, &request).await,
            methods::GET_ALL_TRANSACTIONS => {
                transaction::handle_get_all_transactions(&state, &request).await
            }
            methods::COUNT_TRANSACTIONS => {
                transaction::handle_count_transactions(&state, &request).await
            }
            methods::GET_BLOCK_HEIGHT => handle_get_block_height(&state, &request).await,
            methods::GET_STATS => handle_get_stats(&state, &request).await,
            methods::GET_SMT_STATUS => handle_get_smt_status(&state, &request).await,
            methods::GET_CANONICAL_STATE_SNAPSHOT => {
                handle_get_canonical_state_snapshot(&state, &request).await
            }
            methods::COMPARE_CANONICAL_STATE_SNAPSHOT => {
                handle_compare_canonical_state_snapshot(&state, &request).await
            }
            methods::BUILD_NATIVE_TRANSFER => handle_build_native_transfer(&state, &request).await,
            methods::BUILD_NATIVE_COIN_CONSOLIDATION => {
                handle_build_native_coin_consolidation(&state, &request).await
            }
            methods::SUBMIT_OBJECT_TRANSFER => {
                handle_submit_object_transfer(&state, &request).await
            }

            // Health
            methods::HEALTH => handle_health(&state, &request).await,
            methods::GET_GAS_INFO => handle_gas_info(&request).await,
            methods::GET_NETWORK_STATUS => handle_network_status(&state, &request).await,

            // Module operations
            methods::BUILD_PUBLISH_MODULE | methods::BUILD_UPGRADE_MODULE => {
                handle_build_publish_module(&state, &request).await
            }
            methods::PUBLISH_MODULE | methods::UPGRADE_MODULE => {
                handle_publish_module(&state, &request).await
            }
            methods::BUILD_PUBLISH_PACKAGE | methods::BUILD_UPGRADE_PACKAGE => {
                handle_build_publish_package(&state, &request).await
            }
            methods::PUBLISH_PACKAGE | methods::UPGRADE_PACKAGE => {
                handle_publish_package(&state, &request).await
            }
            methods::GET_MODULE => handle_get_module(&state, &request).await,
            methods::LIST_MODULES => handle_list_modules(&state, &request).await,
            methods::GET_ACCOUNT_PACKAGES => handle_get_account_packages(&state, &request).await,
            methods::VERIFY_MODULE => handle_verify_module(&state, &request).await,

            // Function calls
            methods::BUILD_CALL_FUNCTION => handle_build_call_function(&state, &request).await,
            methods::BUILD_TOKEN_TRANSFER => handle_build_token_transfer(&state, &request).await,
            methods::BUILD_NFT_TRANSFER => handle_build_nft_transfer(&state, &request).await,
            methods::BUILD_KRC1155_TRANSFER => {
                handle_build_krc1155_transfer(&state, &request).await
            }
            methods::CALL_FUNCTION => handle_call_function(&state, &request).await,
            methods::BUILD_PROGRAMMABLE_TRANSACTION => {
                handle_build_programmable_transaction(&state, &request).await
            }
            methods::SUBMIT_PROGRAMMABLE_TRANSACTION => {
                handle_submit_programmable_transaction(&state, &request).await
            }
            methods::DRY_RUN_PROGRAMMABLE_TRANSACTION => {
                handle_dry_run_programmable_transaction(&state, &request).await
            }
            methods::VIEW_FUNCTION => handle_view_function(&state, &request).await,

            // Web USD faucet: fixed 100 USD claim as one coin object.
            methods::REQUEST_USD_FAUCET => {
                handle_request_usd_faucet(&state, &request, client_ip.as_deref()).await
            }
            methods::GET_USD_FAUCET_STATUS => handle_faucet_usd_status(&request).await,

            // Object queries
            methods::GET_OBJECT => handle_get_object(&state, &request).await,
            methods::GET_OBJECT_BY_REF => handle_get_object_by_ref(&state, &request).await,
            methods::GET_OBJECTS => handle_get_objects(&state, &request).await,
            methods::GET_OWNED_OBJECTS => handle_get_owned_objects(&state, &request).await,
            methods::GET_OBJECTS_BY_TYPE => handle_get_objects_by_type(&state, &request).await,

            // NFT queries
            methods::GET_OWNED_NFTS => handle_get_owned_nfts(&state, &request).await,

            // KRC-1155 queries
            methods::GET_OWNED_KRC1155_BALANCES => {
                handle_get_owned_krc1155_balances(&state, &request).await
            }
            methods::GET_KRC1155_TOKEN_TYPE => {
                handle_get_krc1155_token_type(&state, &request).await
            }

            // collection queries
            methods::LIST_COLLECTIONS => handle_list_collections(&state, &request).await,
            methods::GET_NFTS_BY_COLLECTION => {
                handle_get_nfts_by_collection(&state, &request).await
            }

            _ => error_response(request.id, RpcError::method_not_found(&request.method)),
        }
    };
    let response = match run_rpc_dispatch(dispatch).await {
        Ok(response) => response,
        Err(error) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(internal_error_response(request_id, error)),
            )
                .into_response();
        }
    };

    (StatusCode::OK, Json(response)).into_response()
}

/// Serve the zkLogin Groth16 proving key (public material — proving keys
/// are not secret). The operator points `KANARI_ZKLOGIN_PK_PATH` at the
/// ceremony PK file; unset/missing yields 404 so clients fall back to the
/// linkable JWT bundle path. This is the distribution leg of the prover
/// infrastructure (clients cache the ~42 MiB file locally).
/// Cached proving key bytes: the file is immutable public material and can be
/// tens of MiB, so re-reading it per request (×128 concurrent) was an
/// unauthenticated memory-exhaustion vector.
static ZKLOGIN_PK_CACHE: std::sync::Mutex<Option<(std::path::PathBuf, axum::body::Bytes)>> =
    std::sync::Mutex::new(None);

async fn handle_zklogin_pk(State(state): State<RpcServerState>) -> Response {
    let Some(path) = state.zklogin_pk_path.as_ref() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "proving key not configured on this node",
        )
            .into_response();
    };
    let cached = {
        let guard = ZKLOGIN_PK_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .filter(|(cached_path, _)| cached_path == path)
            .map(|(_, bytes)| bytes.clone())
    };
    let bytes = match cached {
        Some(bytes) => bytes,
        None => {
            match tokio::fs::metadata(path).await {
                Ok(meta) if meta.len() <= MAX_ZKLOGIN_PK_BYTES as u64 => {}
                Ok(_) => {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                        "configured proving key exceeds size cap",
                    )
                        .into_response();
                }
                Err(_) => {
                    return (
                        StatusCode::NOT_FOUND,
                        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                        "proving key file not found",
                    )
                        .into_response();
                }
            }
            match tokio::fs::read(path).await {
                Ok(file_bytes) => {
                    let bytes = axum::body::Bytes::from(file_bytes);
                    let mut guard =
                        ZKLOGIN_PK_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    *guard = Some((path.clone(), bytes.clone()));
                    bytes
                }
                Err(_) => {
                    return (
                        StatusCode::NOT_FOUND,
                        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                        "proving key file not found",
                    )
                        .into_response();
                }
            }
        }
    };
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
}

/// Salt-service request body (hex fields decode fail-closed).
#[derive(serde::Deserialize)]
struct SaltRequestJson {
    jwt: String,
    ephemeral_pubkey: String,
    randomness: String,
    max_epoch: u64,
    ephemeral_sig: String,
}

/// Custodial salt recovery (`POST /zklogin/salt`): returns the caller's
/// per-account random salt after JWT + nonce + ephemeral-possession
/// verification (see `shared_crypto::salt_service` for the
/// trust model). Unconfigured service answers 404; an uninstalled
/// admission policy (no pinned JWKS/allowlists) answers 503.
async fn handle_zklogin_salt(
    State(state): State<RpcServerState>,
    Json(req): Json<SaltRequestJson>,
) -> Response {
    use kanari_crypto::SignatureError;
    use shared_crypto::salt_service::SaltServiceRequest;

    let Some(service) = state.zklogin_salt_service.clone() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "salt service not configured on this node",
        )
            .into_response();
    };
    let Some(policy) = kanari_crypto::signatures::zk_authenticator::zklogin_admission_policy()
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "zkLogin admission policy not installed on this node",
        )
            .into_response();
    };
    let Some(pinned_jwks) = policy.pinned_jwks.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "zkLogin admission policy has no pinned JWKS",
        )
            .into_response();
    };

    let decode_hex = |s: &str| hex::decode(s.trim().trim_start_matches("0x"));
    let (ephemeral_pubkey, ephemeral_sig) =
        match (decode_hex(&req.ephemeral_pubkey), decode_hex(&req.ephemeral_sig)) {
            (Ok(p), Ok(s)) => (p, s),
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    "hex fields must be hex-encoded",
                )
                    .into_response();
            }
        };
    let randomness: [u8; 32] =
        match decode_hex(&req.randomness).ok().and_then(|b| b.try_into().ok()) {
            Some(r) => r,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    "randomness must be 32 bytes",
                )
                    .into_response();
            }
        };

    let salt_req = SaltServiceRequest {
        jwt: req.jwt,
        ephemeral_pubkey,
        randomness,
        max_epoch: req.max_epoch,
        ephemeral_sig,
    };
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let current_epoch = state.engine.get_stats().epoch;

    // Run the CPU-bound JWT/RSA verification on the blocking pool: this route
    // is not dispatched through `run_rpc_dispatch`, and locking a std mutex on
    // a Tokio worker would stall the runtime under concurrent requests. The
    // guard is created inside the blocking task (MutexGuard is not Send).
    let service_for_task = service.clone();
    let allowed_issuers = policy.allowed_issuers.clone();
    let allowed_audiences = policy.allowed_audiences.clone();
    let verified = tokio::task::spawn_blocking(move || {
        let mut guard = service_for_task.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.resolve_salt(
            &salt_req,
            &pinned_jwks,
            &allowed_issuers,
            &allowed_audiences,
            now_secs,
            current_epoch,
        )
    })
    .await
    .unwrap_or_else(|error| {
        Err(SignatureError::InvalidFormat(format!("salt verification task failed: {error}")))
    });
    match verified {
        Ok(salt) => Json(serde_json::json!({ "salt_hex": hex::encode(salt) })).into_response(),
        Err(SignatureError::InvalidFormat(_)) | Err(SignatureError::InvalidPublicKey(_)) => (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "malformed salt request",
        )
            .into_response(),
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "salt request rejected",
        )
            .into_response(),
    }
}

/// Handle Prometheus metrics
async fn handle_metrics(State(state): State<RpcServerState>) -> Response {
    let result =
        run_rpc_dispatch(async move { state.engine.export_consensus_metrics_prometheus() }).await;
    match result {
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            error,
        )
            .into_response(),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            format!("failed to export metrics: {error}"),
        )
            .into_response(),
        Ok(Ok(metrics)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
            metrics,
        )
            .into_response(),
    }
}

fn ensure_rpc_bind_safe(addr: &str) -> Result<()> {
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
    let auth_configured =
        std::env::var("KANARI_RPC_AUTH_TOKEN").ok().is_some_and(|v| !v.trim().is_empty());
    let allow_insecure_public = match std::env::var("KANARI_RPC_ALLOW_INSECURE_PUBLIC") {
        Ok(v) => kanari_types::env::parse_bool_flag(v.trim())
            .unwrap_or_else(|| panic!("Invalid KANARI_RPC_ALLOW_INSECURE_PUBLIC: {v}")),
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => panic!("Invalid KANARI_RPC_ALLOW_INSECURE_PUBLIC: {e}"),
    };
    if !is_loopback && !auth_configured && !allow_insecure_public {
        anyhow::bail!(
            "Refusing to bind RPC to non-loopback address without KANARI_RPC_AUTH_TOKEN; set KANARI_RPC_AUTH_TOKEN or KANARI_RPC_ALLOW_INSECURE_PUBLIC=1 for an explicitly insecure deployment"
        );
    }
    Ok(())
}

/// Start RPC server
pub async fn start_server(engine: Arc<BlockchainEngine>, addr: &str) -> Result<()> {
    start_server_with_auth_token(engine, addr, rpc_auth_token_from_env()).await
}

/// Start RPC server with an explicit bearer token (tests). `None` keeps the
/// server open; production callers use [`start_server`] which reads
/// `KANARI_RPC_AUTH_TOKEN`.
pub async fn start_server_with_auth_token(
    engine: Arc<BlockchainEngine>,
    addr: &str,
    auth_token: Option<std::sync::Arc<str>>,
) -> Result<()> {
    let state = RpcServerState::new(engine);
    let app = create_router_with_anti_spam_and_auth_token(state, auth_token);
    ensure_rpc_bind_safe(addr)?;

    info!("Starting RPC server on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;

    Ok(())
}

/// Start RPC server with transaction broadcaster
pub async fn start_server_with_transaction_broadcaster(
    engine: Arc<BlockchainEngine>,
    addr: &str,
    broadcaster: impl Fn(SignedTransaction) -> Result<()> + Send + Sync + 'static,
) -> Result<()> {
    let state = RpcServerState::with_transaction_broadcaster(engine, broadcaster);
    let app = create_router_with_anti_spam(state);
    ensure_rpc_bind_safe(addr)?;

    info!("Starting RPC server on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;

    Ok(())
}

/// Serve the RPC app on an already-bound listener.
///
/// Lets the caller bind first and fail fast on an unbindable address instead
/// of logging "ready" for a server that never started.
pub async fn start_server_on_listener(
    listener: tokio::net::TcpListener,
    engine: Arc<BlockchainEngine>,
    broadcaster: impl Fn(SignedTransaction) -> Result<()> + Send + Sync + 'static,
) -> Result<()> {
    let state = RpcServerState::with_transaction_broadcaster(engine, broadcaster);
    let app = create_router_with_anti_spam(state);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

/// Handle health check
async fn handle_health(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let report = state.engine.runtime_health_report();

    let health = HealthStatus {
        status: report.status().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_seconds: state.started_at.elapsed().as_secs(),
        sync_status: if report.guards.network == "local" {
            "local".to_string()
        } else {
            "unknown".to_string()
        },
        network: report.guards.network,
        supply_invariants_ok: report.supply_invariants_ok,
        supply_invariant_error: report.supply_invariant_error,
        fail_fast_enabled: report.guards.fail_fast_supply_enabled,
        strict_persistence_required: report.guards.strict_persistence_required,
        strict_checkpoint_roots: report.guards.strict_checkpoint_roots,
        persistent_storage_available: report.guards.persistent_storage_available,
    };

    respond_with_serialize(request.id, health)
}

async fn handle_gas_info(request: &RpcRequest) -> RpcResponse {
    let config = GasConfig::default();
    let requested = config.default_transaction_gas_price();
    let response = GasInfoResponse {
        model: GAS_MODEL.to_string(),
        requested_gas_price: requested,
        effective_gas_price: effective_gas_price(requested),
        minimum_gas_price: config.min_gas_price,
        gas_limit: config.max_gas_per_tx,
        storage_price_per_byte: config.storage_price_per_byte,
        storage_rebate_rate: config.storage_rebate_rate,
    };
    respond_with_serialize(request.id, response)
}

async fn handle_network_status(state: &RpcServerState, request: &RpcRequest) -> RpcResponse {
    let local_authority_id = state.engine.authority_id().to_string();
    let authorities = state
        .engine
        .authorities()
        .iter()
        .map(|authority_id| NetworkAuthorityStatus {
            authority_id: authority_id.clone(),
            local: authority_id == &local_authority_id,
        })
        .collect::<Vec<_>>();

    let status =
        NetworkStatus { local_authority_id, authority_count: authorities.len(), authorities };

    respond_with_serialize(request.id, status)
}
