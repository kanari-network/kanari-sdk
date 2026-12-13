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
    /// Custodial salt service (`POST /zklogin/salt`): derived-salt mode
    /// (stateless derivation) with the master key held by the salt
    /// service itself, separate from the chain DB (Sui/Enoki model).
    /// `None` only when the service key cannot be loaded/created:
    /// endpoint answers 404.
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

/// Passphrase that unlocks/encrypts the salt master key at rest
/// (AES-256-GCM + Argon2id via `kanari_crypto::encryption`). Read once
/// at construction. Without it the salt service stays disabled
/// (fail-closed): a plaintext key file is never created or accepted.
fn salt_master_key_passphrase_from_env() -> Option<String> {
    std::env::var("KANARI_ZKLOGIN_SALT_PASSPHRASE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn encrypt_master_key(key: &[u8; 32], passphrase: &str) -> Result<String, String> {
    let encrypted = kanari_crypto::encryption::encrypt_data(key, passphrase)
        .map_err(|e| format!("cannot encrypt salt master key: {e}"))?;
    serde_json::to_string(&encrypted)
        .map_err(|e| format!("cannot serialize encrypted salt master key: {e}"))
}

fn decrypt_master_key(text: &str, passphrase: &str) -> Result<[u8; 32], String> {
    let encrypted: kanari_crypto::encryption::EncryptedData = serde_json::from_str(text)
        .map_err(|e| format!("salt master key file is not an encrypted key document: {e}"))?;
    let bytes = kanari_crypto::encryption::decrypt_data(&encrypted, passphrase).map_err(|_| {
        "cannot decrypt salt master key (wrong KANARI_ZKLOGIN_SALT_PASSPHRASE?)".to_string()
    })?;
    bytes.try_into().map_err(|_| "decrypted salt master key has wrong length".to_string())
}

/// Write the encrypted key document (owner-only 0600 on Unix).
/// `overwrite` (legacy migration) writes a temp file then renames, so
/// a crash mid-write can never truncate the only copy of the key.
fn write_master_key_file(
    path: &std::path::Path,
    contents: &str,
    overwrite: bool,
) -> Result<(), String> {
    let tmp_path = path.with_extension("key.tmp");
    let target = if overwrite { &tmp_path } else { path };
    if overwrite {
        let _ = std::fs::remove_file(target);
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(target)
            .map_err(|e| format!("cannot create salt master key {}: {e}", target.display()))?;
        f.write_all(contents.as_bytes())
            .and_then(|()| f.write_all(b"\n"))
            .map_err(|e| format!("cannot write salt master key {}: {e}", target.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(target, format!("{contents}\n"))
            .map_err(|e| format!("cannot write salt master key {}: {e}", target.display()))?;
    }
    if overwrite {
        std::fs::rename(target, path)
            .map_err(|e| format!("cannot install salt master key {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Load-or-create the salt-service master key file, encrypted at rest
/// (AES-256-GCM + Argon2id, passphrase from `KANARI_ZKLOGIN_SALT_PASSPHRASE`).
/// The file IS the salt root of trust: back it up (with the passphrase)
/// and never rotate it — every served address is derived from it.
///
/// Legacy plaintext hex files are migrated in place to the encrypted
/// form using the SAME key bytes (addresses unchanged) when a
/// passphrase is supplied; without one they are refused, never used.
fn load_or_create_master_key_file(
    path: &std::path::Path,
    passphrase: Option<&str>,
) -> Result<[u8; 32], String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let text = existing.trim();
        // Authoritative format: encrypted v2 document.
        if let Ok(encrypted) =
            serde_json::from_str::<kanari_crypto::encryption::EncryptedData>(text)
        {
            if encrypted.version >= 2 {
                let pass = passphrase.ok_or(
                    "salt master key file is encrypted at rest; set \
                     KANARI_ZKLOGIN_SALT_PASSPHRASE to unlock it",
                )?;
                return decrypt_master_key(text, pass);
            }
        }
        // Legacy plaintext hex: migrate in place (same key) or refuse.
        if let Some(key) = parse_master_key_hex(text) {
            let pass = passphrase.ok_or_else(|| {
                format!(
                    "legacy plaintext salt master key at {} is no longer accepted; set \
                     KANARI_ZKLOGIN_SALT_PASSPHRASE to migrate it to encrypted form \
                     (same key material, addresses unchanged)",
                    path.display()
                )
            })?;
            let contents = encrypt_master_key(&key, pass)?;
            write_master_key_file(path, &contents, true)?;
            tracing::warn!(
                "migrated legacy plaintext zkLogin salt master key at {} to encrypted form \
                 (same key material — BACK IT UP with its passphrase and never rotate it)",
                path.display()
            );
            return Ok(key);
        }
        return Err(format!("salt master key file {} is malformed", path.display()));
    }
    let pass = passphrase.ok_or(
        "KANARI_ZKLOGIN_SALT_PASSPHRASE is not set; refusing to create a \
         plaintext salt master key file (set it to enable the salt service)",
    )?;
    let key = kanari_crypto::signatures::zklogin::generate_randomness()
        .map_err(|e| format!("cannot generate salt master key: {e:?}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let contents = encrypt_master_key(&key, pass)?;
    write_master_key_file(path, &contents, false)?;
    tracing::warn!(
        "generated encrypted zkLogin salt master key at {} — BACK IT UP with \
         KANARI_ZKLOGIN_SALT_PASSPHRASE and never rotate it",
        path.display()
    );
    Ok(key)
}

/// Salt-service secret location: its own directory beside the chain DB
/// (`<data_dir>/../kanari-zklogin-salt/`), deliberately separate from
/// the chain database so wiping/recreating the chain does not rotate
/// derived addresses — the service secret outlives chain resets, like
/// Enoki's salt-service key. `None` without a chain data dir.
fn salt_master_key_path() -> Option<std::path::PathBuf> {
    let db_dir = zklogin_data_dir_from_env()?;
    let service_dir = match db_dir.parent() {
        Some(parent) => parent.join("kanari-zklogin-salt"),
        None => db_dir.join("../kanari-zklogin-salt"),
    };
    Some(service_dir.join("salt-master.key"))
}

/// Load the derived-salt service once at construction from the
/// service-held master key (created on first start). Fail-closed: a
/// malformed key disables the endpoint instead of deriving salts from
/// a wrong key.
fn load_salt_service()
-> Option<Arc<std::sync::Mutex<kanari_crypto::signatures::salt_service::SaltService>>> {
    use kanari_crypto::signatures::salt_service::SaltService;
    let key_path = salt_master_key_path()?;
    let passphrase = salt_master_key_passphrase_from_env();
    match load_or_create_master_key_file(&key_path, passphrase.as_deref()) {
        Ok(master_key) => {
            tracing::info!("zkLogin derived-salt service enabled");
            Some(Arc::new(std::sync::Mutex::new(SaltService::new(master_key))))
        }
        Err(e) => {
            tracing::error!("{e}; salt service disabled");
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
