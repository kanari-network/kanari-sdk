// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RPC bind safety and server startup entry points.

use super::*;
use crate::rpc_limits::{host_header_is_loopback, rpc_auth_token_from_env};
use tracing::info;

fn ensure_rpc_bind_safe(addr: &str, auth_token: Option<&str>) -> Result<()> {
    ensure_rpc_bind_safe_with_tls_config(addr, auth_token, || {
        crate::rpc_tls::rpc_tls_paths_from_env().map(|paths| paths.is_some())
    })
}

fn ensure_rpc_bind_safe_with_tls_config(
    addr: &str,
    auth_token: Option<&str>,
    tls_configured: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    let is_loopback = host_header_is_loopback(addr);
    // A present-but-short token is a misconfiguration, not a credential:
    // fail closed instead of silently serving with weak/no protection.
    if let Some(token) = auth_token.map(str::trim).filter(|v| !v.is_empty())
        && token.len() < 16
    {
        anyhow::bail!("KANARI_RPC_AUTH_TOKEN must be at least 16 characters");
    }
    // Use the token actually installed on this router, not the process env.
    let auth_configured = auth_token.is_some_and(|v| v.trim().len() >= 16);
    if !is_loopback && !auth_configured {
        anyhow::bail!(
            "Refusing to bind RPC to non-loopback address without KANARI_RPC_AUTH_TOKEN; set KANARI_RPC_AUTH_TOKEN (gates privileged RPC endpoints; public reads/submits stay open)"
        );
    }
    // No plaintext fallback off-loopback: a token over plain HTTP is
    // observable and replayable by any on-path party, so non-loopback binds
    // additionally require TLS (KANARI_RPC_TLS_CERT/KEY) or must stay on
    // loopback. Partial TLS env config already bails in the paths reader.
    if !is_loopback && (!cfg!(feature = "tls") || !tls_configured()?) {
        anyhow::bail!(
            "Refusing to bind RPC to non-loopback address without TLS; \
                 set KANARI_RPC_TLS_CERT and KANARI_RPC_TLS_KEY (or bind loopback)"
        );
    }
    Ok(())
}

/// Start RPC server
pub async fn start_server(engine: Arc<BlockchainEngine>, addr: &str) -> Result<()> {
    start_server_with_auth_token(engine, addr, rpc_auth_token_from_env()).await
}

/// Start RPC server with an explicit bearer token (tests). `None` leaves
/// privileged endpoints ungated (the bind gate still applies); production
/// callers use [`start_server`] which reads `KANARI_RPC_AUTH_TOKEN`.
pub async fn start_server_with_auth_token(
    engine: Arc<BlockchainEngine>,
    addr: &str,
    auth_token: Option<std::sync::Arc<str>>,
) -> Result<()> {
    let state = RpcServerState::new(engine);
    let app = create_router_with_anti_spam_and_auth_token(state, auth_token.clone());
    ensure_rpc_bind_safe(addr, auth_token.as_deref())?;

    info!("Starting RPC server on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc_tls::serve_rpc_app(listener, app).await?;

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
    let env_token = rpc_auth_token_from_env();
    ensure_rpc_bind_safe(addr, env_token.as_deref())?;

    info!("Starting RPC server on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc_tls::serve_rpc_app(listener, app).await?;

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
    start_server_on_listener_with_extra_metrics(listener, engine, broadcaster, None).await
}

pub async fn start_server_on_listener_with_extra_metrics(
    listener: tokio::net::TcpListener,
    engine: Arc<BlockchainEngine>,
    broadcaster: impl Fn(SignedTransaction) -> Result<()> + Send + Sync + 'static,
    extra_metrics_provider: Option<Arc<dyn Fn() -> String + Send + Sync>>,
) -> Result<()> {
    // Enforce the bind-safety rule here too: this entry point is public and
    // an embedded caller could otherwise expose a fully open RPC on a public
    // interface without a token.
    let local_addr = listener.local_addr()?;
    let env_token = rpc_auth_token_from_env();
    ensure_rpc_bind_safe(&local_addr.to_string(), env_token.as_deref())?;
    let mut state = RpcServerState::with_transaction_broadcaster(engine, broadcaster);
    if let Some(p) = extra_metrics_provider {
        state = state.with_extra_metrics_provider(p);
    }
    let app = create_router_with_anti_spam(state);
    crate::rpc_tls::serve_rpc_app(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod bind_gate_tests {
    use super::*;

    #[test]
    fn short_token_is_rejected_even_on_loopback() {
        let err = ensure_rpc_bind_safe("127.0.0.1:19001", Some("short"))
            .expect_err("short token must fail closed");
        assert!(err.to_string().contains("at least 16 characters"), "{err:#}");
    }

    #[test]
    fn non_loopback_requires_token_long_enough() {
        assert!(ensure_rpc_bind_safe("0.0.0.0:19001", None).is_err());
        assert!(ensure_rpc_bind_safe("127.0.0.1:19001", None).is_ok());
    }

    #[test]
    fn non_loopback_requires_tls_even_with_token() {
        let err =
            ensure_rpc_bind_safe_with_tls_config("0.0.0.0:19001", Some("0123456789abcdef"), || {
                Ok(false)
            })
            .expect_err("non-loopback without TLS must fail closed");
        assert!(err.to_string().contains("without TLS"), "{err:#}");
    }
}
