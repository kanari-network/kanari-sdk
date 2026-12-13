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

pub mod balance;
pub mod block;
pub mod constants;
pub mod krc_1155;
pub mod module;
pub mod nft;
mod rpc_runtime;
mod rpc_server;
pub mod transaction;

#[cfg(test)]
pub(crate) use constants::{
    RPC_RATE_LIMIT_PER_WINDOW, RPC_RATE_LIMIT_WINDOW, RPC_RATE_LIMITER_MAX_TRACKED_IPS,
};
#[cfg(test)]
pub(crate) use rpc_runtime::run_rpc_dispatch;
#[cfg(test)]
pub(crate) use rpc_server::RpcRateLimiter;
pub use rpc_server::{
    create_router, create_router_with_anti_spam, start_server,
    start_server_with_transaction_broadcaster,
};

type TransactionBroadcaster = Arc<dyn Fn(SignedTransaction) -> Result<()> + Send + Sync>;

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
    /// Custodial salt service (`POST /zklogin/salt`), loaded once from
    /// `KANARI_ZKLOGIN_SALT_MASTER_KEY` (derived-salt mode: stateless,
    /// no store file). `None` when unset/invalid: endpoint answers 404.
    pub(crate) zklogin_salt_service:
        Option<Arc<std::sync::Mutex<kanari_crypto::signatures::salt_service::SaltService>>>,
}

/// Chain data directory (set by node startup via `KANARI_STATE_DB`),
/// used for default zkLogin file locations. `None` in embedded/test
/// contexts without a data dir.
fn zklogin_data_dir_from_env() -> Option<std::path::PathBuf> {
    std::env::var("KANARI_STATE_DB")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
}

fn zklogin_pk_path_from_env() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var("KANARI_ZKLOGIN_PK_PATH").ok().filter(|s| !s.trim().is_empty()) {
        return Some(std::path::PathBuf::from(p));
    }
    // Enabled from the start: serve the conventional ceremony output
    // location when present (the handler 404s until the file exists).
    zklogin_data_dir_from_env().map(|d| d.join("zklogin").join("ceremony.pk"))
}

fn parse_master_key_hex(text: &str) -> Option<[u8; 32]> {
    hex::decode(text.trim()).ok().and_then(|b| b.try_into().ok())
}

/// Load-or-create the persisted master key file (hex, owner-only on
/// Unix). Created once with OS randomness on first start and reused
/// across restarts — the file IS the salt root of trust: back it up
/// encrypted, never rotate it (every served address would change).
fn load_or_create_master_key_file(path: &std::path::Path) -> Result<[u8; 32], String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        return parse_master_key_hex(&existing)
            .ok_or_else(|| format!("salt master key file {} is malformed", path.display()));
    }
    let key = kanari_crypto::signatures::zklogin::generate_randomness()
        .map_err(|e| format!("cannot generate salt master key: {e:?}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("cannot create salt master key {}: {e}", path.display()))?;
        f.write_all(format!("{}\n", hex::encode(key)).as_bytes())
            .map_err(|e| format!("cannot write salt master key {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, format!("{}\n", hex::encode(key)))
            .map_err(|e| format!("cannot write salt master key {}: {e}", path.display()))?;
    }
    tracing::warn!(
        "generated persisted zkLogin salt master key at {} — BACK IT UP encrypted and never rotate it",
        path.display()
    );
    Ok(key)
}

/// Load the derived-salt service once at construction. Key source, in
/// order: `KANARI_ZKLOGIN_SALT_MASTER_KEY` env (operator/KMS-injected,
/// recommended for production), else the persisted key file under the
/// chain data dir (created on first start so the service is enabled
/// from the beginning). Fail-closed: a malformed env key or key file
/// disables the endpoint instead of deriving salts from a wrong key.
fn load_salt_service_from_env()
-> Option<Arc<std::sync::Mutex<kanari_crypto::signatures::salt_service::SaltService>>> {
    use kanari_crypto::signatures::salt_service::SaltService;
    let master_key: [u8; 32] = if let Ok(key_hex) = std::env::var("KANARI_ZKLOGIN_SALT_MASTER_KEY")
    {
        if key_hex.trim().is_empty() {
            return None;
        }
        match parse_master_key_hex(&key_hex) {
            Some(k) => k,
            None => {
                tracing::error!(
                    "KANARI_ZKLOGIN_SALT_MASTER_KEY must be 64 hex chars; salt service disabled"
                );
                return None;
            }
        }
    } else {
        let key_path = std::env::var("KANARI_ZKLOGIN_SALT_MASTER_KEY_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                zklogin_data_dir_from_env().map(|d| d.join("zklogin").join("salt-master.key"))
            })?;
        match load_or_create_master_key_file(&key_path) {
            Ok(k) => k,
            Err(e) => {
                tracing::error!("{e}; salt service disabled");
                return None;
            }
        }
    };
    tracing::info!("zkLogin derived-salt service enabled");
    Some(Arc::new(std::sync::Mutex::new(SaltService::new(master_key))))
}

impl RpcServerState {
    pub fn new(engine: Arc<BlockchainEngine>) -> Self {
        Self {
            engine,
            transaction_broadcaster: None,
            started_at: Instant::now(),
            zklogin_pk_path: zklogin_pk_path_from_env(),
            zklogin_salt_service: load_salt_service_from_env(),
        }
    }

    pub fn with_transaction_broadcaster(
        engine: Arc<BlockchainEngine>,
        broadcaster: impl Fn(SignedTransaction) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            engine,
            transaction_broadcaster: Some(Arc::new(broadcaster)),
            started_at: Instant::now(),
            zklogin_pk_path: zklogin_pk_path_from_env(),
            zklogin_salt_service: load_salt_service_from_env(),
        }
    }

    /// Install a salt service directly (tests / embedded operators).
    #[must_use]
    pub fn with_zklogin_salt_service(
        mut self,
        service: kanari_crypto::signatures::salt_service::SaltService,
    ) -> Self {
        self.zklogin_salt_service = Some(Arc::new(std::sync::Mutex::new(service)));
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
    error_response(id, RpcError::internal_error(message.into()))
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
