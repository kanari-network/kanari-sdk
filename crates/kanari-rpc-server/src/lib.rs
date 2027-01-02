// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Kanari RPC Server
//!
//! JSON-RPC server for Kanari blockchain using Axum framework

use anyhow::Result;
use kanari_core::BlockchainEngine;
use kanari_rpc_api::*;
use kanari_types::transaction::SignedTransaction;

use std::sync::Arc;
use std::time::Instant;

#[cfg(test)]
pub(crate) use zklogin::{load_or_create_master_key_file, parse_master_key_hex};
use zklogin::{load_salt_service, zklogin_pk_path_from_env};

pub mod balance;
pub mod block;
pub mod constants;
pub mod krc_1155;
pub mod module;
pub mod nft;
mod rpc_bind;
mod rpc_dispatch;
mod rpc_health;
mod rpc_limits;
mod rpc_runtime;
mod rpc_server;
mod rpc_tls;
pub mod transaction;
mod zklogin;

#[cfg(test)]
pub(crate) use constants::{
    RPC_RATE_LIMIT_PER_WINDOW, RPC_RATE_LIMIT_WINDOW, RPC_RATE_LIMITER_MAX_TRACKED_IPS,
};
pub use rpc_bind::{
    start_server, start_server_on_listener, start_server_on_listener_with_extra_metrics,
    start_server_with_auth_token, start_server_with_transaction_broadcaster,
};
#[cfg(test)]
pub(crate) use rpc_limits::RpcRateLimiter;
pub use rpc_limits::{FileBackedRateLimiter, RpcRateLimitBackend};
#[cfg(test)]
pub(crate) use rpc_runtime::run_rpc_dispatch;
pub use rpc_server::{
    create_router, create_router_with_anti_spam, create_router_with_anti_spam_and_auth_token,
    create_router_with_auth_token,
};

type TransactionBroadcaster = Arc<dyn Fn(SignedTransaction) -> Result<()> + Send + Sync>;

type MetricsProvider = Arc<dyn Fn() -> String + Send + Sync>;

/// RPC server state
#[derive(Clone)]
pub struct RpcServerState {
    pub engine: Arc<BlockchainEngine>,
    transaction_broadcaster: Option<TransactionBroadcaster>,
    started_at: Instant,
    /// zkLogin proving-key file served at `GET /zklogin/pk`, read once from
    /// `KANARI_ZKLOGIN_PK_PATH` at construction (never per-request, so a
    /// request cannot flip trust roots via the process environment).
    zklogin_pk_path: Option<std::path::PathBuf>,
    /// Custodial salt service (`POST /zklogin/salt`): derived-salt mode
    /// (stateless derivation) with the master key held by the salt
    /// service itself, separate from the chain DB (Sui/Enoki model).
    /// `None` only when the service key cannot be loaded/created:
    /// endpoint answers 404.
    pub(crate) zklogin_salt_service: Option<Arc<shared_crypto::salt_service::SaltService>>,
    /// Bearer token protecting privileged RPC methods/routes only (faucet
    /// mint, canonical snapshots, SMT status, metrics, zkLogin salt).
    /// Public reads and signed-transaction submits are open, like Sui's
    /// public fullnode RPC, so CLI/app clients need no token for them.
    /// Installed by the router constructors; `None` = not configured.
    pub(crate) rpc_auth_token: Option<std::sync::Arc<str>>,
    /// When true (`KANARI_RPC_REQUIRE_AUTH=1` at construction), every
    /// JSON-RPC method requires the bearer token, not just privileged ones.
    pub(crate) rpc_require_auth: bool,
    /// Optional shared rate-limit backend (see `RpcRateLimitBackend`);
    /// `None` uses the built-in in-memory limiter in the anti-spam router.
    pub(crate) rate_limit_backend:
        Option<std::sync::Arc<dyn crate::rpc_limits::RpcRateLimitBackend>>,
    /// Optional extra Prometheus metrics (e.g. node sync/security counters).
    pub(crate) extra_metrics_provider: Option<MetricsProvider>,
}

impl RpcServerState {
    pub fn with_extra_metrics_provider(mut self, provider: MetricsProvider) -> Self {
        self.extra_metrics_provider = Some(provider);
        self
    }

    /// Install a shared rate-limit backend (e.g. Redis-backed) for the
    /// anti-spam router; default is the built-in in-memory limiter.
    pub fn with_rate_limit_backend(
        mut self,
        backend: std::sync::Arc<dyn crate::rpc_limits::RpcRateLimitBackend>,
    ) -> Self {
        self.rate_limit_backend = Some(backend);
        self
    }

    fn build(
        engine: Arc<BlockchainEngine>,
        transaction_broadcaster: Option<TransactionBroadcaster>,
    ) -> Self {
        Self {
            engine,
            transaction_broadcaster,
            started_at: Instant::now(),
            zklogin_pk_path: zklogin_pk_path_from_env(),
            zklogin_salt_service: load_salt_service(),
            rpc_auth_token: None,
            rpc_require_auth: crate::rpc_limits::rpc_require_auth_from_env(),
            rate_limit_backend: None,
            extra_metrics_provider: None,
        }
    }

    pub fn new(engine: Arc<BlockchainEngine>) -> Self {
        Self::build(engine, None)
    }

    pub fn with_transaction_broadcaster(
        engine: Arc<BlockchainEngine>,
        broadcaster: impl Fn(SignedTransaction) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self::build(engine, Some(Arc::new(broadcaster)))
    }

    /// Install a salt service directly (tests / embedded operators).
    #[must_use]
    pub fn with_zklogin_salt_service(
        mut self,
        service: shared_crypto::salt_service::SaltService,
    ) -> Self {
        self.zklogin_salt_service = Some(Arc::new(service));
        self
    }

    /// Override the proving-key path served at `GET /zklogin/pk`
    /// (operator/tests; the PK is public material, integrity comes from
    /// the on-chain VK pin at admission).
    #[must_use]
    pub fn with_zklogin_pk_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.zklogin_pk_path = Some(path.into());
        self
    }

    pub fn broadcast_submitted_transaction(&self, signed_tx: SignedTransaction) {
        if let Some(broadcaster) = &self.transaction_broadcaster
            && let Err(e) = broadcaster(signed_tx)
        {
            tracing::warn!("Failed to broadcast submitted transaction: {}", e);
        }
    }
}

fn error_response(id: u64, error: RpcError) -> RpcResponse {
    RpcResponse {
        jsonrpc: crate::constants::JSONRPC_VERSION.to_string(),
        result: None,
        error: Some(error),
        id,
    }
}

fn respond_with_value(id: u64, val: serde_json::Value) -> RpcResponse {
    RpcResponse {
        jsonrpc: crate::constants::JSONRPC_VERSION.to_string(),
        result: Some(val),
        error: None,
        id,
    }
}

pub(crate) fn invalid_params_response(id: u64, message: impl Into<String>) -> RpcResponse {
    error_response(id, RpcError::invalid_params(message.into()))
}

pub(crate) fn internal_error_response(id: u64, message: impl Into<String>) -> RpcResponse {
    let message = message.into();
    // Not-found is a client-visible outcome, not an internal failure: keep
    // the stable message so clients can recover, while never echoing storage
    // paths or backend internals for real errors.
    if message.to_ascii_lowercase().contains("not found") {
        return error_response(id, RpcError::not_found(message));
    }
    tracing::error!(rpc_id = id, "RPC internal error: {message}");
    error_response(id, RpcError::internal_error("Internal RPC error"))
}

/// Optional page window for list endpoints that historically returned every
/// row: `{ "limit": N, "cursor": "<last id from the previous page>" }`.
///
/// The response keeps its original array shape; the client resumes by passing
/// the id of the last element it received back as `cursor`. Cursors compare
/// against the endpoint's sorted id order, so pages never repeat or skip rows.
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct PageParams {
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) cursor: Option<String>,
}

impl PageParams {
    /// Parse from JSON-RPC params, treating `null` (no params) as the default
    /// unbounded-page request.
    pub(crate) fn parse(id: u64, params: &serde_json::Value) -> Result<Self, Box<RpcResponse>> {
        if params.is_null() { Ok(Self::default()) } else { parse_params(id, params) }
    }

    /// Effective page size, always bounded.
    ///
    /// A missing `limit` is a default page, not "return everything": unbounded
    /// defaults turn one unauthenticated request into a full-state scan and
    /// JSON serialization. Callers that need more walk `next_cursor`.
    pub(crate) fn effective_limit(&self) -> usize {
        self.limit
            .unwrap_or(crate::constants::DEFAULT_OBJECT_PAGE_SIZE)
            .clamp(1, crate::constants::MAX_OBJECT_PAGE_SIZE)
    }

    /// Whether a sorted id is at or before the cursor and must be skipped.
    pub(crate) fn is_before_or_at_cursor(&self, id: &str) -> bool {
        self.cursor.as_deref().is_some_and(|cursor| id <= cursor)
    }
}

pub(crate) fn parse_params<T: serde::de::DeserializeOwned>(
    id: u64,
    params: &serde_json::Value,
) -> Result<T, Box<RpcResponse>> {
    serde_json::from_value(params.clone())
        .map_err(|e| Box::new(invalid_params_response(id, e.to_string())))
}

pub(crate) fn parse_labeled_params<T: serde::de::DeserializeOwned>(
    id: u64,
    params: &serde_json::Value,
    label: &str,
) -> Result<T, Box<RpcResponse>> {
    serde_json::from_value(params.clone())
        .map_err(|e| Box::new(invalid_params_response(id, format!("Invalid {}: {}", label, e))))
}

pub(crate) fn first_array_param(
    id: u64,
    params: &serde_json::Value,
) -> Result<&serde_json::Value, Box<RpcResponse>> {
    let arr = params
        .as_array()
        .ok_or_else(|| Box::new(invalid_params_response(id, "Expected array params")))?;
    arr.first().ok_or_else(|| Box::new(invalid_params_response(id, "Empty params array")))
}

fn respond_with_serialize<T: serde::Serialize>(id: u64, v: T) -> RpcResponse {
    match serde_json::to_value(v) {
        Ok(val) => respond_with_value(id, val),
        Err(e) => internal_error_response(id, format!("Serialization failed: {}", e)),
    }
}

#[cfg(test)]
#[path = "../tests/unit/lib_tests.rs"]
mod tests;
