// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! HD-wallet and mnemonic management helpers.
//!
//! ## Mnemonic derivation migration
//!
//! `derive_keypair_from_mnemonic` (the Kotlin/Flutter FFI entry point) now
//! derives through the HD path domain (`Kanari-HD-v2`, default Kanari path
//! `m/44'/637'/0'/0/0`, see [`hd_wallet::derive_keypair_from_path`]), the same
//! derivation used by [`create_hd_wallet`] and the wallet/CLI path API. It
//! previously derived from the raw BIP39 seed under the legacy
//! `Kanari-Mnemonic-v2` domain, so **addresses created before the migration do
//! not reproduce from the same mnemonic**.
//!
//! To restore an old address, derive with the legacy domain instead: compute
//! the BIP39 seed (`bip39::Mnemonic::to_seed("")`, 64 bytes) and call
//! `kanari_crypto::keys::keypair_from_seed` (exposed by the Kotlin binding as
//! `derive_keypair_from_seed_api`), or call
//! `kanari_crypto::keys::keypair_from_mnemonic` directly. Both reproduce the
//! pre-migration keypair; the HD path above does not.

use super::{Wallet, WalletError, save_wallet, validation};
use crate::{Keystore, compression, encryption, hd_wallet};
use laza_crypto::keys::CurveType;
use move_core_types::account_address::AccountAddress;
use std::str::FromStr;

/// Create a child wallet derived from the stored mnemonic at the given path.
/// The created wallet is automatically saved to the keystore and set as active.
#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) mod verus_mnemonic_spec {
    use vstd::prelude::*;
    verus! {
        pub open spec fn spec_mnemonic_size_valid(len: usize, max: usize) -> bool {
            len > 0usize && len <= max
        }
        pub fn mnemonic_size_valid(len: usize, max: usize) -> (r: bool)
            ensures r == spec_mnemonic_size_valid(len, max),
        {
            len > 0usize && len <= max
        }
    }
}

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) use verus_mnemonic_spec::mnemonic_size_valid;

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
#[inline]
pub(crate) fn mnemonic_size_valid(len: usize, max: usize) -> bool {
    len > 0 && len <= max
}

pub fn create_wallet_from_hd(
    password: &str,
    derivation_path: &str,
    curve: CurveType,
) -> Result<Wallet, WalletError> {
    let wallet = create_hd_wallet(password, derivation_path, curve)?;
    save_hd_wallet(&wallet, password)?;
    Ok(wallet)
}

/// Create (but do not persist) a child wallet derived from the stored mnemonic
/// at the given BIP44-shaped, domain-separated path label. Returns the wallet.
pub fn create_hd_wallet(
    password: &str,
    derivation_path: &str,
    curve: CurveType,
) -> Result<Wallet, WalletError> {
    let mnemonic_phrase = load_mnemonic(password)?;

    // BIP39 passphrase is independent of the keystore password: using the
    // password here made derived addresses change on password rotation and
    // disagree with the Flutter/Kotlin/keytool paths, which pass "".
    let key_pair =
        hd_wallet::derive_keypair_from_path(&mnemonic_phrase, "", derivation_path, curve)?;

    let address = AccountAddress::from_str(&key_pair.address)
        .map_err(|e| WalletError::SerializationError(format!("Invalid derived address: {e}")))?;

    let priv_key = {
        let zk = key_pair.export_private_key_secure();
        zk.to_string()
    };

    Ok(Wallet::new(address, priv_key, String::new(), Some(derivation_path.to_string()), curve))
}

/// Persist a previously-created HD child wallet into the keystore using
/// the standard `save_wallet` path.
pub fn save_hd_wallet(wallet: &Wallet, password: &str) -> Result<(), WalletError> {
    save_wallet(
        &wallet.address,
        &wallet.private_key,
        &wallet.seed_phrase,
        wallet.derivation_path.as_deref(),
        password,
        wallet.curve_type,
    )
}

/// Save mnemonic phrase to keystore.
pub fn save_mnemonic(
    mnemonic: &str,
    password: &str,
    addresses: Vec<String>,
) -> Result<(), WalletError> {
    let mut keystore = Keystore::load().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    save_mnemonic_to_keystore(&mut keystore, mnemonic, password, addresses)
}

#[doc(hidden)]
pub fn save_mnemonic_to_keystore(
    keystore: &mut Keystore,
    mnemonic: &str,
    password: &str,
    addresses: Vec<String>,
) -> Result<(), WalletError> {
    validation::validate_storage_password(password)?;

    const MAX_MNEMONIC_SIZE: usize = 10240;
    if !mnemonic_size_valid(mnemonic.len(), MAX_MNEMONIC_SIZE) {
        if mnemonic.is_empty() {
            return Err(WalletError::EncryptionError("Empty mnemonic not allowed".to_string()));
        }
        return Err(WalletError::SerializationError(format!(
            "Mnemonic data too large: {} bytes (max: {})",
            mnemonic.len(),
            MAX_MNEMONIC_SIZE
        )));
    }

    // A save overwrites any stored mnemonic, so validate the BIP39 checksum
    // and wordlist first: garbage must never replace a recoverable seed.
    bip39::Mnemonic::parse(mnemonic)
        .map_err(|e| WalletError::SerializationError(format!("Invalid mnemonic: {e}")))?;

    // Reject duplicate addresses to avoid ambiguous mnemonic metadata.
    let mut seen = std::collections::HashSet::new();
    for addr in &addresses {
        if !seen.insert(addr.as_str()) {
            return Err(WalletError::SerializationError(format!(
                "Duplicate address in mnemonic metadata: {addr}"
            )));
        }
    }

    // No compression before encryption: ciphertext length must not leak
    // information about the mnemonic's content.
    let encrypted_data = encryption::encrypt_data(mnemonic.as_bytes(), password)
        .map_err(|e| WalletError::EncryptionError(e.to_string()))?;

    keystore
        .set_mnemonic(encrypted_data, addresses)
        .map_err(|e| WalletError::KeystoreError(e.to_string()))?;

    Ok(())
}

/// Load mnemonic phrase from keystore.
pub fn load_mnemonic(password: &str) -> Result<zeroize::Zeroizing<String>, WalletError> {
    let keystore = Keystore::load().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    load_mnemonic_from_keystore(&keystore, password)
}

#[doc(hidden)]
pub fn load_mnemonic_from_keystore(
    keystore: &Keystore,
    password: &str,
) -> Result<zeroize::Zeroizing<String>, WalletError> {
    if password.is_empty() {
        return Err(WalletError::InvalidPassword);
    }

    let encrypted_data = keystore
        .get_mnemonic()
        .ok_or_else(|| WalletError::NotFound("Mnemonic not found".to_string()))?;

    let decrypted = encryption::decrypt_data_zeroizing(encrypted_data, password)
        .map_err(|_| WalletError::InvalidPassword)?;

    // Current entries are plain UTF-8; older ones are zstd-compressed.
    if let Ok(mnemonic) = std::str::from_utf8(&decrypted) {
        return Ok(zeroize::Zeroizing::new(mnemonic.to_string()));
    }
    let mut decompressed = compression::decompress_data(&decrypted)
        .map_err(|e| WalletError::DecryptionError(format!("Failed to decompress mnemonic: {e}")))?;
    let mnemonic = std::str::from_utf8(&decompressed)
        .map_err(|e| WalletError::DecryptionError(format!("Invalid UTF-8 in mnemonic: {e}")))?
        .to_string();
    zeroize::Zeroize::zeroize(&mut decompressed);
    Ok(zeroize::Zeroizing::new(mnemonic))
}

/// Get addresses derived from mnemonic.
pub fn get_mnemonic_addresses() -> Result<Vec<String>, WalletError> {
    let keystore = Keystore::load().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    Ok(get_mnemonic_addresses_from_keystore(&keystore))
}

#[doc(hidden)]
pub fn get_mnemonic_addresses_from_keystore(keystore: &Keystore) -> Vec<String> {
    keystore.get_mnemonic_addresses().clone()
}

/// Check if mnemonic exists in keystore.
#[must_use]
pub fn check_mnemonic_exists() -> bool {
    Keystore::load().is_ok_and(|keystore| keystore.has_mnemonic())
}

#[doc(hidden)]
pub fn mnemonic_exists_in_keystore(keystore: &Keystore) -> bool {
    keystore.has_mnemonic()
}

/// Remove mnemonic from keystore.
pub fn remove_mnemonic() -> Result<(), WalletError> {
    let mut keystore = Keystore::load().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    remove_mnemonic_from_keystore(&mut keystore)
}

#[doc(hidden)]
pub fn remove_mnemonic_from_keystore(keystore: &mut Keystore) -> Result<(), WalletError> {
    keystore.remove_mnemonic().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    Ok(())
}
