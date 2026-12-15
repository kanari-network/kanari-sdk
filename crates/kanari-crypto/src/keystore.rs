// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Keystore management functionality
//!
//! This module handles the kanari.keystore format for secure storage of wallet information.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use thiserror::Error;

/// Maximum number of keys allowed in keystore to prevent DoS
const MAX_KEYSTORE_KEYS: usize = 10_000;

use crate::encryption::EncryptedData;

mod path;
mod storage;
pub use path::{get_keystore_path, keystore_exists};

/// Errors related to keystore operations
#[derive(Error, Debug)]
pub enum KeystoreError {
    #[error("IO error: {0}")]
    IoError(#[from] io::Error),

    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("Key not found: {0}")]
    KeyNotFound(String),

    #[error("Invalid keystore format")]
    InvalidFormat,

    #[error("Password verification failed")]
    PasswordVerificationFailed,

    #[error("Keystore is locked")]
    Locked,

    #[error("Keystore is corrupted: {0}")]
    Corrupted(String),

    #[error("Access denied: {0}")]
    AccessDenied(String),

    #[error("Backup error: {0}")]
    BackupError(String),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("Insecure keystore permissions at {path}: {reason}")]
    InsecurePermissions { path: String, reason: String },
}

/// Structure representing the keystore file
/// Note: Default trait is derived but should not be used directly for creating keystores
/// Always use Keystore::new() or Keystore::load() to ensure proper initialization
#[derive(Serialize, Deserialize)]
pub struct Keystore {
    /// Individual wallet keys by address
    pub keys: HashMap<String, EncryptedData>,

    /// Mnemonic phrase information
    pub mnemonic: MnemonicStore,

    /// Whether the password is empty
    #[serde(default)]
    pub is_password_empty: bool,

    /// Version of the keystore format
    #[serde(default = "default_keystore_version")]
    pub version: String,

    /// Last modified timestamp
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<u64>,

    /// Disk location bound to this instance. It is deliberately not serialized:
    /// a keystore file is portable, while its local storage location is not.
    #[serde(skip)]
    storage_path: Option<PathBuf>,
}

fn default_keystore_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Structure for storing mnemonic phrases
#[derive(Serialize, Deserialize, Default)]
pub struct MnemonicStore {
    /// List of addresses derived from the mnemonic
    pub addresses: Vec<String>,

    /// Encrypted mnemonic phrase
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mnemonic_phrase_encryption: Option<EncryptedData>,
}

impl Keystore {
    /// Create a new empty keystore with proper initialization
    #[must_use]
    pub fn new() -> Self {
        Self::with_storage_path(None)
    }

    fn with_storage_path(storage_path: Option<PathBuf>) -> Self {
        Self {
            keys: HashMap::new(),
            mnemonic: MnemonicStore::default(),
            is_password_empty: false,
            version: default_keystore_version(),
            last_modified: None,
            storage_path,
        }
    }

    /// Load keystore from disk
    pub fn load() -> Result<Self, KeystoreError> {
        Self::load_from_path(get_keystore_path())
    }

    /// Load a keystore from an explicit path.
    ///
    /// This keeps tests and embedded callers isolated from the user's default
    /// wallet while preserving `load()` as the production convenience API.
    pub fn load_from_path(keystore_path: impl Into<PathBuf>) -> Result<Self, KeystoreError> {
        let keystore_path = keystore_path.into();

        if !keystore_path.exists() {
            return Ok(Self::with_storage_path(Some(keystore_path)));
        }

        // Refuse to read credentials from a file other local users can
        // read or write. This runs before any decryption attempt.
        storage::verify_secure_permissions(&keystore_path)?;

        // Fast path: shared lock, read-only. A load that needs no format
        // migration never rewrites the file (or its mtime).
        let keystore = {
            let _guard = storage::acquire_shared_lock(&keystore_path)?;
            let keystore_data = storage::read_to_string(&keystore_path)?;
            serde_json::from_str::<Keystore>(&keystore_data)?
        };

        let mut keystore = keystore;
        keystore.storage_path = Some(keystore_path);
        Ok(keystore)
    }

    /// Atomically load, mutate, and save a keystore under one exclusive lock.
    ///
    /// This is the safe path for read-modify-write updates: it prevents lost
    /// updates when multiple processes/threads mutate the same keystore file.
    /// The closure must mutate the keystore in memory only; do not call
    /// [`Self::save`] from inside the closure.
    pub fn transact(
        keystore_path: impl Into<PathBuf>,
        f: impl FnOnce(&mut Keystore) -> Result<(), KeystoreError>,
    ) -> Result<Keystore, KeystoreError> {
        let keystore_path = keystore_path.into();
        storage::ensure_parent_dir(&keystore_path)?;
        let _guard = storage::acquire_exclusive_lock(&keystore_path)?;

        let mut keystore = if keystore_path.exists() {
            storage::verify_secure_permissions(&keystore_path)?;
            let data = storage::read_to_string(&keystore_path)?;
            serde_json::from_str::<Keystore>(&data)?
        } else {
            Keystore::with_storage_path(Some(keystore_path.clone()))
        };
        keystore.storage_path = Some(keystore_path.clone());

        f(&mut keystore)?;
        keystore.write_locked()?;
        Ok(keystore)
    }

    /// Save keystore to disk with atomic write.
    pub fn save(&mut self) -> Result<(), KeystoreError> {
        let keystore_path = self.storage_path.clone().unwrap_or_else(get_keystore_path);
        storage::ensure_parent_dir(&keystore_path)?;

        let _guard = storage::acquire_exclusive_lock(&keystore_path)?;
        self.write_locked()?;

        // Lock is released when `_guard` is dropped at function exit

        Ok(())
    }

    /// Serialize and atomically publish the keystore while the caller holds
    /// the exclusive keystore lock. Never call this without that lock.
    fn write_locked(&mut self) -> Result<(), KeystoreError> {
        let keystore_path = self.storage_path.clone().unwrap_or_else(get_keystore_path);
        storage::ensure_parent_dir(&keystore_path)?;

        // Update last modified timestamp
        self.last_modified = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| KeystoreError::InvalidPath(format!("System time error: {}", e)))?
                .as_secs(),
        );

        let keystore_data = serde_json::to_string_pretty(self)?;
        storage::atomic_write_string(&keystore_path, &keystore_data)
    }

    /// Add a wallet to the keystore (atomic load-mutate-save).
    pub fn add_wallet(
        &mut self,
        address: &str,
        encrypted_data: EncryptedData,
    ) -> Result<(), KeystoreError> {
        let path = self.storage_path.clone().unwrap_or_else(get_keystore_path);
        let address = address.to_string();
        let encrypted_data = encrypted_data.clone();
        let updated = Keystore::transact(path, |ks| {
            if !ks.keys.contains_key(&address) && ks.keys.len() >= MAX_KEYSTORE_KEYS {
                return Err(KeystoreError::InvalidFormat);
            }
            ks.keys.insert(address.clone(), encrypted_data.clone());
            Ok(())
        })?;
        *self = updated;
        Ok(())
    }

    /// Get a wallet from the keystore
    pub fn get_wallet(&self, address: &str) -> Option<&EncryptedData> {
        self.keys.get(address)
    }

    /// Remove a wallet from the keystore (atomic load-mutate-save).
    pub fn remove_wallet(&mut self, address: &str) -> Result<(), KeystoreError> {
        let path = self.storage_path.clone().unwrap_or_else(get_keystore_path);
        let address = address.to_string();
        let updated = Keystore::transact(path, |ks| {
            if ks.keys.remove(&address).is_none() {
                return Err(KeystoreError::KeyNotFound(address.clone()));
            }
            // Also remove from mnemonic addresses if present
            ks.mnemonic.addresses.retain(|addr| addr != &address);
            Ok(())
        })?;
        *self = updated;
        Ok(())
    }

    /// Check if a wallet exists in the keystore
    pub fn wallet_exists(&self, address: &str) -> bool {
        self.keys.contains_key(address)
    }

    /// List all wallets in the keystore
    pub fn list_wallets(&self) -> Vec<String> {
        self.keys.keys().cloned().collect()
    }

    /// Set encrypted mnemonic phrase (atomic load-mutate-save).
    pub fn set_mnemonic(
        &mut self,
        encrypted_mnemonic: EncryptedData,
        addresses: Vec<String>,
    ) -> Result<(), KeystoreError> {
        let path = self.storage_path.clone().unwrap_or_else(get_keystore_path);
        let encrypted_mnemonic = encrypted_mnemonic.clone();
        let addresses = addresses.clone();
        let updated = Keystore::transact(path, |ks| {
            ks.mnemonic.mnemonic_phrase_encryption = Some(encrypted_mnemonic.clone());
            ks.mnemonic.addresses = addresses.clone();
            Ok(())
        })?;
        *self = updated;
        Ok(())
    }

    /// Get encrypted mnemonic phrase
    pub fn get_mnemonic(&self) -> Option<&EncryptedData> {
        self.mnemonic.mnemonic_phrase_encryption.as_ref()
    }

    /// Get addresses derived from mnemonic
    pub fn get_mnemonic_addresses(&self) -> &Vec<String> {
        &self.mnemonic.addresses
    }

    /// Remove mnemonic and all associated data (atomic load-mutate-save).
    pub fn remove_mnemonic(&mut self) -> Result<(), KeystoreError> {
        let path = self.storage_path.clone().unwrap_or_else(get_keystore_path);
        let updated = Keystore::transact(path, |ks| {
            ks.mnemonic.mnemonic_phrase_encryption = None;
            ks.mnemonic.addresses.clear();
            Ok(())
        })?;
        *self = updated;
        Ok(())
    }

    /// Check if mnemonic exists
    pub fn has_mnemonic(&self) -> bool {
        self.mnemonic.mnemonic_phrase_encryption.is_some()
    }

    /// Validate keystore integrity
    pub fn validate(&self) -> Result<(), KeystoreError> {
        // Prevent DoS: limit maximum keys to validate
        const MAX_KEYS_TO_VALIDATE: usize = 10_000;

        // Check version compatibility
        if self.version.is_empty() {
            return Err(KeystoreError::InvalidFormat);
        }

        // Check key count limit
        if self.keys.len() > MAX_KEYS_TO_VALIDATE {
            return Err(KeystoreError::Corrupted(format!(
                "Keystore contains too many keys: {} (max: {})",
                self.keys.len(),
                MAX_KEYS_TO_VALIDATE
            )));
        }

        // Validate all encrypted data entries
        for (address, encrypted_data) in &self.keys {
            match encrypted_data.get_ciphertext() {
                Ok(ciphertext) if ciphertext.is_empty() => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Empty ciphertext for address: {}",
                        address
                    )));
                }
                Err(e) => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Invalid ciphertext for address {}: {}",
                        address, e
                    )));
                }
                _ => {}
            }

            match encrypted_data.get_nonce() {
                Ok(nonce) if nonce.is_empty() => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Empty nonce for address: {}",
                        address
                    )));
                }
                Err(e) => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Invalid nonce for address {}: {}",
                        address, e
                    )));
                }
                _ => {}
            }
        }

        Ok(())
    }
}

impl Default for Keystore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "../tests/unit/keystore_test.rs"]
mod tests;
