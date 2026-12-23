// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RPC bind safety and server startup entry points.

use super::*;
use crate::rpc_limits::rpc_auth_token_from_env;
use std::net::SocketAddr;
use tracing::info;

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
    // Enforce the bind-safety rule here too: this entry point is public and
    // an embedded caller could otherwise expose a fully open RPC on a public
    // interface without a token.
    let local_addr = listener.local_addr()?;
    ensure_rpc_bind_safe(&local_addr.to_string())?;
    let state = RpcServerState::with_transaction_broadcaster(engine, broadcaster);
    let app = create_router_with_anti_spam(state);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
