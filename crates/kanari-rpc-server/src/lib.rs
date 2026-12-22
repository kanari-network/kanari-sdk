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
    create_router, create_router_with_anti_spam, create_router_with_anti_spam_and_auth_token,
    create_router_with_auth_token, start_server, start_server_on_listener,
    start_server_with_auth_token, start_server_with_transaction_broadcaster,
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
    /// Custodial salt service (`POST /zklogin/salt`): derived-salt mode
    /// (stateless derivation) with the master key held by the salt
    /// service itself, separate from the chain DB (Sui/Enoki model).
    /// `None` only when the service key cannot be loaded/created:
    /// endpoint answers 404.
    pub(crate) zklogin_salt_service:
        Option<Arc<std::sync::Mutex<shared_crypto::salt_service::SaltService>>>,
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

#[cfg(test)]
fn parse_master_key_hex(text: &str) -> Option<[u8; 32]> {
    hex::decode(text.trim()).ok().and_then(|b| b.try_into().ok())
}

/// Test seam: exercises the canonical salt-key module (`kanari_crypto`)
/// through the same entry point the node uses.
#[cfg(test)]
fn load_or_create_master_key_file(
    path: &std::path::Path,
    passphrase: Option<&str>,
) -> Result<[u8; 32], String> {
    shared_crypto::salt_key::load_or_create(path, passphrase)
        .map(|loaded| loaded.key)
        .map_err(|e| e.to_string())
}

/// Salt-service secret location: its own directory beside the chain DB
/// (`<data_dir>/../kanari-zklogin-salt/`), deliberately separate from
/// the chain database so wiping/recreating the chain does not rotate
/// derived addresses — the service secret outlives chain resets, like
/// Enoki's salt-service key.
fn salt_master_key_path() -> Option<std::path::PathBuf> {
    shared_crypto::salt_key::default_key_path()
}

/// Load the derived-salt service once at construction from the
/// service-held master key (created on first start when a passphrase is
/// configured). Fail-closed: any key error disables the endpoint
/// instead of deriving salts from a wrong key.
fn load_salt_service() -> Option<Arc<std::sync::Mutex<shared_crypto::salt_service::SaltService>>> {
    use shared_crypto::salt_key::{self, SaltKeyError};
    use shared_crypto::salt_service::SaltService;

    let Some(key_path) = salt_master_key_path() else {
        tracing::info!("zkLogin salt service disabled: no chain data dir");
        return None;
    };
    let passphrase = match salt_key::resolve_passphrase() {
        Ok(passphrase) => passphrase,
        Err(err) => {
            tracing::error!("{err}; salt service disabled");
            return None;
        }
    };
    match salt_key::load_or_create(&key_path, passphrase.as_deref().map(String::as_str)) {
        Ok(loaded) => {
            if loaded.created {
                tracing::warn!(
                    "generated encrypted zkLogin salt master key at {} — BACK IT UP with its \
                     passphrase and never rotate it",
                    key_path.display()
                );
            }
            if loaded.migrated_legacy_plaintext {
                tracing::warn!(
                    "migrated legacy plaintext zkLogin salt master key at {} to encrypted form \
                     (same key material — addresses unchanged; back it up with its passphrase)",
                    key_path.display()
                );
            }
            tracing::info!(
                "zkLogin derived-salt service enabled (key fingerprint {})",
                salt_key::key_fingerprint(&loaded.key)
            );
            Some(Arc::new(std::sync::Mutex::new(SaltService::new(loaded.key))))
        }
        Err(SaltKeyError::MissingPassphrase | SaltKeyError::Locked) => {
            tracing::warn!(
                "zkLogin salt service disabled: passphrase not set (configure {} or {})",
                salt_key::PASSPHRASE_ENV,
                salt_key::PASSPHRASE_FILE_ENV
            );
            None
        }
        Err(err) => {
            tracing::error!("{err}; salt service disabled");
            None
        }
    }
}

impl RpcServerState {
    pub fn new(engine: Arc<BlockchainEngine>) -> Self {
        Self {
            engine,
            transaction_broadcaster: None,
            started_at: Instant::now(),
            zklogin_pk_path: zklogin_pk_path_from_env(),
            zklogin_salt_service: load_salt_service(),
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
            zklogin_salt_service: load_salt_service(),
        }
    }

    /// Install a salt service directly (tests / embedded operators).
    #[must_use]
    pub fn with_zklogin_salt_service(
        mut self,
        service: shared_crypto::salt_service::SaltService,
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
