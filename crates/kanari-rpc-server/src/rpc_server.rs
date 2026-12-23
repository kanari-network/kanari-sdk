// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::rpc_dispatch::handle_rpc;
use crate::rpc_health::handle_metrics;
use crate::rpc_limits::*;
use crate::zklogin::{handle_zklogin_pk, handle_zklogin_salt};
use axum::{
    Router,
    http::StatusCode,
    middleware::{self},
    routing::{get, post},
};
use std::time::Duration;
use tower_http::{limit::RequestBodyLimitLayer, timeout::TimeoutLayer};

use crate::constants::{
    MAX_RPC_BODY_BYTES, RPC_CONCURRENCY_LIMIT, RPC_ROUTE_METRICS, RPC_ROUTE_ROOT, RPC_ROUTE_RPC,
    RPC_ROUTE_ZKLOGIN_PK, RPC_ROUTE_ZKLOGIN_SALT, RPC_TIMEOUT_SECS,
};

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
    // Same token source as the auth layer (router state), not the env.
    let host_check_token = auth_token.clone();

    Router::new()
        .route(RPC_ROUTE_ROOT, post(handle_rpc))
        .route(RPC_ROUTE_RPC, post(handle_rpc))
        .route(RPC_ROUTE_METRICS, get(handle_metrics))
        .route(RPC_ROUTE_ZKLOGIN_PK, get(handle_zklogin_pk))
        .route(RPC_ROUTE_ZKLOGIN_SALT, post(handle_zklogin_salt))
        .layer(middleware::from_fn_with_state(host_check_token, enforce_loopback_host))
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
