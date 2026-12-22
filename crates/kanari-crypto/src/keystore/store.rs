// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::encryption::EncryptedData;

use super::error::KeystoreError;
use super::path::get_keystore_path;
use super::storage;

/// Maximum number of keys allowed in keystore to prevent DoS
const MAX_KEYSTORE_KEYS: usize = 10_000;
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

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) mod verus_keystore_spec {
    use vstd::prelude::*;
    verus! {
        pub open spec fn spec_key_count_within_limit(len: usize) -> bool {
            len <= 10_000usize
        }
        pub fn key_count_within_limit(len: usize) -> (r: bool)
            ensures r == spec_key_count_within_limit(len),
        {
            len <= 10_000usize
        }

        pub open spec fn spec_version_non_empty(len: usize) -> bool {
            len > 0usize
        }
        pub fn version_non_empty(len: usize) -> (r: bool)
            ensures r == spec_version_non_empty(len),
        {
            len > 0usize
        }
    }
}

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) use verus_keystore_spec::{key_count_within_limit, version_non_empty};

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
#[inline]
pub(crate) fn key_count_within_limit(len: usize) -> bool {
    len <= Keystore::MAX_KEYS_TO_VALIDATE
}

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
#[inline]
pub(crate) fn version_non_empty(len: usize) -> bool {
    len > 0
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
        if !Self::existing_regular_keystore_file(&keystore_path)? {
            return Ok(Self::with_storage_path(Some(keystore_path)));
        }

        let _guard = storage::acquire_shared_lock(&keystore_path)?;
        let mut keystore = Self::read_locked(&keystore_path)?;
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
        // Fail fast on an existing symlink/non-regular target before parent
        // hardening: `ensure_parent_dir` verifies the parent directory's
        // mode/ACL first (e.g. a keystore path directly in a shared `/tmp`
        // would report the parent-mode error instead of "must be a regular
        // file"), and it must not chmod a shared parent for a target it is
        // about to reject anyway. This is only a rejection pre-check — the
        // existence decision is re-made under the lock below.
        let _ = Self::existing_regular_keystore_file(&keystore_path)?;
        storage::ensure_parent_dir(&keystore_path)?;
        let _guard = storage::acquire_exclusive_lock(&keystore_path)?;

        // Decide existence only while holding the lock: a pre-lock check is
        // stale by the time the lock is granted, and a concurrent first
        // writer would have its keystore silently overwritten.
        let mut keystore = if Self::existing_regular_keystore_file(&keystore_path)? {
            Self::read_locked(&keystore_path)?
        } else {
            Keystore::with_storage_path(Some(keystore_path.clone()))
        };
        keystore.storage_path = Some(keystore_path.clone());

        f(&mut keystore)?;
        keystore.write_locked(&keystore_path)?;
        Ok(keystore)
    }

    /// Save keystore to disk with atomic write.
    pub fn save(&mut self) -> Result<(), KeystoreError> {
        let keystore_path = self.storage_path_or_default();
        let _guard = storage::acquire_exclusive_lock(&keystore_path)?;
        self.write_locked(&keystore_path)?;
        Ok(())
    }

    /// Serialize and atomically publish the keystore while the caller holds
    /// the exclusive keystore lock. Never call this without that lock.
    fn write_locked(&mut self, keystore_path: &Path) -> Result<(), KeystoreError> {
        storage::ensure_parent_dir(keystore_path)?;

        // Update last modified timestamp
        self.last_modified = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| KeystoreError::InvalidPath(format!("System time error: {}", e)))?
                .as_secs(),
        );

        self.validate()?;
        let keystore_data = serde_json::to_string_pretty(self)?;
        storage::atomic_write_string(keystore_path, &keystore_data)
    }

    fn read_locked(path: &Path) -> Result<Keystore, KeystoreError> {
        // NOTE: no full validate() on read: legacy keystores (e.g. array-form
        // encrypted payloads) must stay loadable; per-use operations still
        // fail closed (decrypt/sign reject invalid entries). validate() runs
        // on every write so corrupt state is never persisted.
        let data = storage::read_to_string(path)?;
        Ok(serde_json::from_str::<Keystore>(&data)?)
    }

    fn existing_regular_keystore_file(path: &Path) -> Result<bool, KeystoreError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(KeystoreError::InsecurePermissions {
                        path: path.display().to_string(),
                        reason: "keystore must not be a symlink".to_string(),
                    });
                }
                if !meta.is_file() {
                    return Err(KeystoreError::InsecurePermissions {
                        path: path.display().to_string(),
                        reason: "keystore must be a regular file".to_string(),
                    });
                }
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(KeystoreError::IoError(e)),
        }
    }
    fn storage_path_or_default(&self) -> PathBuf {
        self.storage_path.clone().unwrap_or_else(get_keystore_path)
    }

    fn mutate(
        &mut self,
        f: impl FnOnce(&mut Keystore) -> Result<(), KeystoreError>,
    ) -> Result<(), KeystoreError> {
        let updated = Keystore::transact(self.storage_path_or_default(), f)?;
        *self = updated;
        Ok(())
    }

    /// Add a wallet to the keystore (atomic load-mutate-save).
    pub fn add_wallet(
        &mut self,
        address: &str,
        encrypted_data: EncryptedData,
    ) -> Result<(), KeystoreError> {
        let address = address.to_string();
        let encrypted_data = encrypted_data.clone();
        self.mutate(|ks| {
            if !ks.keys.contains_key(&address) && ks.keys.len() >= MAX_KEYSTORE_KEYS {
                return Err(KeystoreError::InvalidFormat);
            }
            ks.keys.insert(address.clone(), encrypted_data.clone());
            Ok(())
        })
    }

    /// Get a wallet from the keystore
    pub fn get_wallet(&self, address: &str) -> Option<&EncryptedData> {
        self.keys.get(address)
    }

    /// Remove a wallet from the keystore (atomic load-mutate-save).
    pub fn remove_wallet(&mut self, address: &str) -> Result<(), KeystoreError> {
        let address = address.to_string();
        self.mutate(|ks| {
            if ks.keys.remove(&address).is_none() {
                return Err(KeystoreError::KeyNotFound(address.clone()));
            }
            // Also remove from mnemonic addresses if present
            ks.mnemonic.addresses.retain(|addr| addr != &address);
            Ok(())
        })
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
        let encrypted_mnemonic = encrypted_mnemonic.clone();
        let addresses = addresses.clone();
        self.mutate(|ks| {
            ks.mnemonic.mnemonic_phrase_encryption = Some(encrypted_mnemonic.clone());
            ks.mnemonic.addresses = addresses.clone();
            Ok(())
        })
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
        self.mutate(|ks| {
            ks.mnemonic.mnemonic_phrase_encryption = None;
            ks.mnemonic.addresses.clear();
            Ok(())
        })
    }

    /// Check if mnemonic exists
    pub fn has_mnemonic(&self) -> bool {
        self.mnemonic.mnemonic_phrase_encryption.is_some()
    }

    /// Maximum number of key entries allowed during keystore validation.
    pub(crate) const MAX_KEYS_TO_VALIDATE: usize = 10_000;

    /// Validate keystore integrity
    pub fn validate(&self) -> Result<(), KeystoreError> {
        // Check version compatibility
        if !version_non_empty(self.version.len()) {
            return Err(KeystoreError::InvalidFormat);
        }

        // Check key count limit
        if !key_count_within_limit(self.keys.len()) {
            return Err(KeystoreError::Corrupted(format!(
                "Keystore contains too many keys: {} (max: {})",
                self.keys.len(),
                Self::MAX_KEYS_TO_VALIDATE
            )));
        }

        // Validate mnemonic state (fail-closed for secret payloads; legacy
        // keystores may carry derived-address bookkeeping without the phrase).
        if self.mnemonic.addresses.len() > Self::MAX_KEYS_TO_VALIDATE {
            return Err(KeystoreError::Corrupted(format!(
                "Keystore contains too many mnemonic addresses: {} (max: {})",
                self.mnemonic.addresses.len(),
                Self::MAX_KEYS_TO_VALIDATE
            )));
        }
        {
            let mut seen = std::collections::HashSet::with_capacity(self.mnemonic.addresses.len());
            for addr in &self.mnemonic.addresses {
                if addr.trim().is_empty() {
                    return Err(KeystoreError::Corrupted(
                        "Empty mnemonic address entry".to_string(),
                    ));
                }
                if !seen.insert(addr.as_str()) {
                    return Err(KeystoreError::InvalidFormat);
                }
            }
        }
        if let Some(enc) = &self.mnemonic.mnemonic_phrase_encryption {
            match enc.get_ciphertext() {
                Ok(ciphertext) if ciphertext.is_empty() => {
                    return Err(KeystoreError::Corrupted("Empty mnemonic ciphertext".to_string()));
                }
                Err(e) => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Invalid mnemonic ciphertext: {}",
                        e
                    )));
                }
                _ => {}
            }
            if let Err(e) = enc.get_nonce() {
                return Err(KeystoreError::Corrupted(format!("Invalid mnemonic nonce: {}", e)));
            }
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

        // Validate mnemonic if present.
        if let Some(mnemonic_enc) = &self.mnemonic.mnemonic_phrase_encryption {
            match mnemonic_enc.get_ciphertext() {
                Ok(ciphertext) if ciphertext.is_empty() => {
                    return Err(KeystoreError::Corrupted(
                        "Empty ciphertext for mnemonic".to_string(),
                    ));
                }
                Err(e) => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Invalid ciphertext for mnemonic: {}",
                        e
                    )));
                }
                _ => {}
            }
            match mnemonic_enc.get_nonce() {
                Ok(nonce) if nonce.is_empty() => {
                    return Err(KeystoreError::Corrupted("Empty nonce for mnemonic".to_string()));
                }
                Err(e) => {
                    return Err(KeystoreError::Corrupted(format!(
                        "Invalid nonce for mnemonic: {}",
                        e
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
#[path = "../../tests/unit/keystore_test.rs"]
mod tests;
