// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use laza_crypto::keys::{
    CurveType, LAZA_KEY_PREFIX, LAZAFN_DSA_PREFIX, LAZAHYBRID_PREFIX, LAZAMLDSA_PREFIX,
    LAZAMLKEM_PREFIX, LAZAPQC_PREFIX, LAZASLHDSA_PREFIX, keypair_from_private_key,
};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

use move_core_types::account_address::AccountAddress;

use crate::Keystore;
use crate::compression;
use crate::encryption;
use laza_crypto::signatures;
use zeroize;

use super::config::set_selected_wallet;
use super::error::WalletError;
use super::serde_zeroizing;
use super::validation;
/// Structure representing a wallet with private key and address
/// Private key and seed phrase are sensitive and should be handled carefully
/// Clone is intentionally not derived to avoid duplicating Zeroizing secrets in memory.
/// Use Wallet::new with explicit field copies where duplication is required.
///
/// Deliberately not `Serialize`/`Deserialize`: the on-disk form is the
/// private [`WalletStorageRecord`] below, which is only ever serialized
/// inside the compressed+encrypted save/load path. This prevents accidental
/// plaintext serialization of a live wallet by downstream callers.
pub struct Wallet {
    pub address: AccountAddress,
    /// Private key wrapped in Zeroizing to clear memory on drop
    pub private_key: zeroize::Zeroizing<String>,
    /// Seed phrase wrapped in Zeroizing to clear memory on drop
    pub seed_phrase: zeroize::Zeroizing<String>,
    /// Optional derivation path (e.g. "m/44'/637'/0'/0/0") for HD wallets
    pub derivation_path: Option<String>,
    pub curve_type: CurveType,
    /// In-memory Argon2 password verifier. Never serialized; callers must bind
    /// a password after loading/creating an unlocked wallet before signing.
    password_verifier: Option<zeroize::Zeroizing<String>>,
    /// Cached validated signing curve to avoid repeated key derivation on every sign/verify.
    /// Invalidated on lock/key changes.
    /// (validated curve, fingerprint of the inputs it was validated against).
    /// The key fields are public, so the cache must detect changes instead of
    /// trusting a bare curve value.
    validated_curve_cache: std::sync::Mutex<Option<(CurveType, [u8; 32])>>,
}

/// On-disk TOML record for a wallet. Field names/serde attributes are
/// identical to the former `Wallet` serialization, so existing encrypted
/// wallet blobs remain loadable. Only used inside save/load (compressed +
/// encrypted before it reaches the keystore).
/// Hidden from docs: this is the storage/migration format, not a live wallet.
#[doc(hidden)]
#[derive(Serialize, Deserialize)]
pub struct WalletStorageRecord {
    pub address: AccountAddress,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    #[serde(
        serialize_with = "serde_zeroizing::serialize",
        deserialize_with = "serde_zeroizing::deserialize"
    )]
    pub private_key: zeroize::Zeroizing<String>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    #[serde(
        serialize_with = "serde_zeroizing::serialize",
        deserialize_with = "serde_zeroizing::deserialize"
    )]
    pub seed_phrase: zeroize::Zeroizing<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derivation_path: Option<String>,
    pub curve_type: CurveType,
}

impl From<&Wallet> for WalletStorageRecord {
    fn from(wallet: &Wallet) -> Self {
        Self {
            address: wallet.address,
            private_key: zeroize::Zeroizing::new(wallet.private_key.as_str().to_string()),
            seed_phrase: zeroize::Zeroizing::new(wallet.seed_phrase.as_str().to_string()),
            derivation_path: wallet.derivation_path.clone(),
            curve_type: wallet.curve_type,
        }
    }
}

impl From<WalletStorageRecord> for Wallet {
    fn from(record: WalletStorageRecord) -> Self {
        Self {
            address: record.address,
            private_key: record.private_key,
            seed_phrase: record.seed_phrase,
            derivation_path: record.derivation_path,
            curve_type: record.curve_type,
            password_verifier: None,
            validated_curve_cache: std::sync::Mutex::new(None),
        }
    }
}

// Manual Debug: the derived impl would print the private key and seed
// phrase in plaintext if a Wallet is ever logged with `{:?}`.
impl std::fmt::Debug for Wallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wallet")
            .field("address", &self.address)
            .field("private_key", &"**REDACTED**")
            .field("seed_phrase", &"**REDACTED**")
            .field("derivation_path", &self.derivation_path)
            .field("curve_type", &self.curve_type)
            .field("password_verifier", &self.password_verifier.as_ref().map(|_| "**BOUND**"))
            .finish()
    }
}

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) mod verus_wallet_lock_spec {
    use vstd::prelude::*;
    verus! {
        pub open spec fn spec_wallet_lock_state_is_locked(private_key_len: usize) -> bool {
            private_key_len == 0usize
        }
        pub fn wallet_lock_state_is_locked(private_key_len: usize) -> (r: bool)
            ensures r == spec_wallet_lock_state_is_locked(private_key_len),
        {
            private_key_len == 0usize
        }

        pub open spec fn spec_signing_eligible(is_locked: bool, password_bound: bool) -> bool {
            !is_locked && password_bound
        }
        pub fn signing_eligible(is_locked: bool, password_bound: bool) -> (r: bool)
            ensures r == spec_signing_eligible(is_locked, password_bound),
        {
            !is_locked && password_bound
        }
    }
}

#[cfg(any(feature = "verus", verus_keep_ghost))]
pub(crate) use verus_wallet_lock_spec::{signing_eligible, wallet_lock_state_is_locked};

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
#[inline]
pub(crate) fn wallet_lock_state_is_locked(private_key_len: usize) -> bool {
    private_key_len == 0
}

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
#[inline]
pub(crate) fn signing_eligible(is_locked: bool, password_bound: bool) -> bool {
    !is_locked && password_bound
}

impl Wallet {
    /// Create a new wallet instance (unbound; call [`Self::bind_password`] before signing).
    pub fn new(
        address: AccountAddress,
        private_key: String,
        seed_phrase: String,
        derivation_path: Option<String>,
        curve_type: CurveType,
    ) -> Self {
        Self {
            address,
            private_key: zeroize::Zeroizing::new(private_key),
            seed_phrase: zeroize::Zeroizing::new(seed_phrase),
            derivation_path,
            curve_type,
            password_verifier: None,
            validated_curve_cache: std::sync::Mutex::new(None),
        }
    }

    /// Bind an in-memory password verifier. Signing requires a matching password.
    pub fn bind_password(&mut self, password: &str) -> Result<(), WalletError> {
        super::validation::validate_storage_password(password)?;
        self.bind_password_without_policy(password)
    }

    /// Bind a password whose correctness was already proven by decryption.
    /// Legacy keystores may have passwords that do not meet today's creation
    /// policy; they must remain loadable and usable.
    pub(crate) fn bind_password_after_decrypt(
        &mut self,
        password: &str,
    ) -> Result<(), WalletError> {
        self.bind_password_without_policy(password)
    }

    fn bind_password_without_policy(&mut self, password: &str) -> Result<(), WalletError> {
        if self.is_locked() {
            return Err(WalletError::SigningError(
                "Cannot bind password on a locked wallet (private key material is cleared)"
                    .to_string(),
            ));
        }
        let hash = laza_crypto::hashs::argon2::hash_password(password.as_bytes())
            .map_err(|e| WalletError::EncryptionError(e.to_string()))?;
        self.password_verifier = Some(zeroize::Zeroizing::new(hash));
        Ok(())
    }

    /// Lock the wallet: zeroize private key, seed phrase and the bound
    /// password verifier in memory. Signing/verification fail closed while
    /// locked. Locking only clears this process's copy; it cannot erase
    /// copies already made by the OS or caller - for that use an external
    /// signer (HSM/enclave) whose key never enters this process.
    pub fn lock(&mut self) {
        self.private_key = zeroize::Zeroizing::new(String::new());
        self.seed_phrase = zeroize::Zeroizing::new(String::new());
        self.password_verifier = None;
        if let Ok(mut guard) = self.validated_curve_cache.lock() {
            *guard = None;
        }
    }

    /// Whether no private key material is currently held in memory.
    pub fn is_locked(&self) -> bool {
        wallet_lock_state_is_locked(self.private_key.len())
    }

    fn verify_bound_password(&self, password: &str) -> Result<(), WalletError> {
        if password.is_empty() {
            return Err(WalletError::InvalidPassword);
        }
        let Some(verifier) = &self.password_verifier else {
            return Err(WalletError::SigningError(
                "Wallet password is not bound; load/unlock with password before signing"
                    .to_string(),
            ));
        };
        if !laza_crypto::hashs::argon2::verify_password(password.as_bytes(), verifier) {
            return Err(WalletError::InvalidPassword);
        }
        Ok(())
    }

    /// Sign a message using this wallet's private key.
    ///
    /// The password is verified against the wallet's bound in-memory Argon2
    /// verifier before any signing key use (fail-closed).
    pub fn sign(&self, message: &[u8], password: &str) -> Result<Vec<u8>, WalletError> {
        // Validate message is not empty
        if message.is_empty() {
            return Err(WalletError::SigningError("Cannot sign empty message".to_string()));
        }
        if !signing_eligible(self.is_locked(), self.password_verifier.is_some()) {
            return Err(WalletError::SigningError(
                "Wallet must be unlocked and password-bound before signing".to_string(),
            ));
        }

        self.verify_bound_password(password)?;

        // Sign the message - use reference to avoid unnecessary clone
        // Zeroizing wrapper already protects the private_key field
        let curve_type = self.validated_signing_curve()?;
        signatures::sign_message(&self.private_key, &Self::tag_message(message), curve_type)
            .map_err(|e| WalletError::SigningError(e.to_string()))
    }

    /// Domain-separate a user message from a transaction hash before signing.
    ///
    /// Transaction signatures are made over a bare 32-byte hash. Without a
    /// tag, a dApp could ask a wallet to sign a 32-byte message that equals a
    /// transaction hash and replay that signature as the transaction's. The
    /// tag makes the two signed byte domains disjoint (the tagged message is
    /// always longer than a hash).
    fn tag_message(message: &[u8]) -> Vec<u8> {
        const MESSAGE_SIGNING_DOMAIN: &[u8] = b"Kanari-Message-v1:";
        let mut tagged = Vec::with_capacity(MESSAGE_SIGNING_DOMAIN.len() + message.len());
        tagged.extend_from_slice(MESSAGE_SIGNING_DOMAIN);
        tagged.extend_from_slice(message);
        tagged
    }

    /// Verify a signature made with this wallet against a message
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<bool, WalletError> {
        // Validate inputs
        if message.is_empty() {
            return Err(WalletError::SigningError("Cannot verify empty message".to_string()));
        }

        if signature.is_empty() {
            return Err(WalletError::SigningError("Cannot verify empty signature".to_string()));
        }
        if self.is_locked() {
            return Err(WalletError::SigningError(
                "Cannot verify with a locked wallet (private key material is cleared)".to_string(),
            ));
        }
        // Recreate a KeyPair from the stored private key so we can use the
        // KeyPair-aware verifier which prefers the explicit `pqc_public_key`
        // field (avoids parsing combined public_key strings).
        let curve_type = self.validated_signing_curve()?;
        let keypair = keypair_from_private_key(&self.private_key, curve_type)
            .map_err(|e| WalletError::VerificationError(e.to_string()))?;

        signatures::verify_signature_with_keypair(&keypair, &Self::tag_message(message), signature)
            .map_err(|e| WalletError::VerificationError(e.to_string()))
    }

    /// Return a signing curve that is proven to match this wallet's private key
    /// and stored address.
    ///
    /// Older wallet files can contain stale `curve_type` metadata after PQC/hybrid
    /// migrations. We do not guess blindly: if the declared curve cannot import
    /// the private key, only accept an inferred curve when deriving it from the
    /// private key produces exactly this wallet address. Ambiguous or mismatched
    /// keys fail closed.
    pub fn validated_signing_curve(&self) -> Result<CurveType, WalletError> {
        if self.private_key.is_empty() {
            return Err(WalletError::KeyCurveMismatch("wallet has no private key".to_string()));
        }

        let fingerprint = self.signing_key_fingerprint()?;
        if let Ok(guard) = self.validated_curve_cache.lock()
            && let Some((curve, cached_fingerprint)) = *guard
            && constant_time_eq_32(&cached_fingerprint, &fingerprint)
        {
            return Ok(curve);
        }

        let resolved = if keypair_matches_wallet(&self.private_key, self.curve_type, &self.address)
        {
            self.curve_type
        } else {
            let matching_curves: Vec<CurveType> =
                candidate_curves_for_private_key(&self.private_key)
                    .into_iter()
                    .filter(|curve| *curve != self.curve_type)
                    .filter(|curve| {
                        keypair_matches_wallet(&self.private_key, *curve, &self.address)
                    })
                    .collect();

            match matching_curves.as_slice() {
                [curve] => *curve,
                [] => {
                    return Err(WalletError::KeyCurveMismatch(format!(
                        "stored curve {} does not match the wallet private key/address",
                        self.curve_type
                    )));
                }
                curves => {
                    return Err(WalletError::KeyCurveMismatch(format!(
                        "private key matches multiple curves for this address: {:?}",
                        curves
                    )));
                }
            }
        };

        if let Ok(mut guard) = self.validated_curve_cache.lock() {
            *guard = Some((resolved, fingerprint));
        }
        Ok(resolved)
    }

    /// Fingerprint of everything the validated-curve cache depends on.
    fn signing_key_fingerprint(&self) -> Result<[u8; 32], WalletError> {
        let curve = format!("{:?}", self.curve_type);
        let digest = laza_crypto::hashs::hash_data_shake256_custom_chunks(
            &[self.address.as_ref(), &[0u8], curve.as_bytes(), &[0u8], self.private_key.as_bytes()],
            32,
        );
        digest.get(..32).and_then(|bytes| bytes.try_into().ok()).ok_or_else(|| {
            WalletError::KeyCurveMismatch("SHAKE-256 returned a short fingerprint".to_string())
        })
    }
}

/// Compare fixed-size secret-derived fingerprints without an early exit.
fn constant_time_eq_32(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn keypair_matches_wallet(
    private_key: &str,
    curve_type: CurveType,
    address: &AccountAddress,
) -> bool {
    keypair_from_private_key(private_key, curve_type)
        .map(|keypair| account_address_matches(&keypair.address, address))
        .unwrap_or(false)
}

fn account_address_matches(derived_address: &str, wallet_address: &AccountAddress) -> bool {
    let normalized = derived_address.trim_start_matches("0x");
    AccountAddress::from_str(normalized).map(|derived| &derived == wallet_address).unwrap_or(false)
}

fn candidate_curves_for_private_key(private_key: &str) -> Vec<CurveType> {
    // LAZA prefixes only (lazacrypto v0.1.0 standard). Specific families
    // are checked before the generic LAZA_KEY_PREFIX, which is itself a
    // prefix of every other LAZA_* constant.
    if private_key.starts_with(LAZAHYBRID_PREFIX) {
        return vec![CurveType::Ed25519Dilithium3, CurveType::K256Dilithium3];
    }

    if private_key.starts_with(LAZAMLDSA_PREFIX) || private_key.starts_with(LAZAPQC_PREFIX) {
        return vec![CurveType::Dilithium2, CurveType::Dilithium3, CurveType::Dilithium5];
    }

    if private_key.starts_with(LAZASLHDSA_PREFIX) {
        return vec![CurveType::SphincsPlusSha256Robust];
    }

    if private_key.starts_with(LAZAFN_DSA_PREFIX) {
        return vec![CurveType::FnDsa512, CurveType::FnDsa1024];
    }

    if private_key.starts_with(LAZAMLKEM_PREFIX) {
        return vec![CurveType::MlKem512, CurveType::MlKem768, CurveType::MlKem1024];
    }

    if private_key.starts_with(LAZA_KEY_PREFIX) || !private_key.contains(':') {
        return vec![
            CurveType::K256,
            CurveType::P256,
            CurveType::P384,
            CurveType::P521,
            CurveType::Ed25519,
        ];
    }

    Vec::new()
}

/// Save a wallet to the keystore
pub fn save_wallet(
    address: &AccountAddress,
    private_key: &str,
    seed_phrase: &str,
    derivation_path: Option<&str>,
    password: &str,
    curve_type: CurveType,
) -> Result<(), WalletError> {
    let mut keystore = Keystore::load().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    let address_str = save_wallet_to_keystore(
        &mut keystore,
        address,
        private_key,
        seed_phrase,
        derivation_path,
        password,
        curve_type,
    )?;
    // Also update the active_address in kanari.yaml
    set_selected_wallet(&address_str)?;
    Ok(())
}

/// Path/keystore-injectable save helper for tests and controlled callers.
#[doc(hidden)]
pub fn save_wallet_to_keystore(
    keystore: &mut Keystore,
    address: &AccountAddress,
    private_key: &str,
    seed_phrase: &str,
    derivation_path: Option<&str>,
    password: &str,
    curve_type: CurveType,
) -> Result<String, WalletError> {
    validation::validate_wallet_secret_inputs(private_key, password)?;
    let formatted_private_key = validation::format_wallet_private_key(private_key);

    // Create the storage record (never serialize a live Wallet)
    let wallet_data = WalletStorageRecord {
        address: *address,
        private_key: zeroize::Zeroizing::new(formatted_private_key),
        seed_phrase: zeroize::Zeroizing::new(seed_phrase.to_string()),
        derivation_path: derivation_path.map(|s| s.to_string()),
        curve_type,
    };

    // Serialize wallet record to TOML (more readable than JSON); the result
    // is encrypted below before reaching the keystore. The intermediate
    // carries the private key / seed phrase, so it is zeroized on drop.
    // Deliberately no compression: compressing a secret before encryption
    // leaks information about its content through the ciphertext length.
    let toml_string = zeroize::Zeroizing::new(
        toml::to_string(&wallet_data)
            .map_err(|e| WalletError::SerializationError(e.to_string()))?,
    );

    // Validate data size before encryption to prevent DoS
    const MAX_WALLET_SIZE: usize = 1024 * 1024; // 1MB should be more than enough for wallet data
    if toml_string.len() > MAX_WALLET_SIZE {
        return Err(WalletError::SerializationError(format!(
            "Wallet data too large: {} bytes (max: {})",
            toml_string.len(),
            MAX_WALLET_SIZE
        )));
    }

    // Encrypt the wallet data.
    let encrypted_data = encryption::encrypt_data(toml_string.as_bytes(), password)
        .map_err(|e| WalletError::EncryptionError(e.to_string()))?;

    // Format address with 0x prefix for consistency
    let address_str = format!("0x{}", hex::encode(address.to_vec()));

    // Add the wallet to the keystore with the address as the key
    keystore
        .add_wallet(&address_str, encrypted_data)
        .map_err(|e| WalletError::KeystoreError(e.to_string()))?;

    Ok(address_str)
}

/// Load a wallet from the keystore
pub fn load_wallet(address: &str, password: &str) -> Result<Wallet, WalletError> {
    let keystore = Keystore::load().map_err(|e| WalletError::KeystoreError(e.to_string()))?;
    load_wallet_from_keystore(&keystore, address, password)
}

/// Path/keystore-injectable load helper for tests and controlled callers.
#[doc(hidden)]
pub fn load_wallet_from_keystore(
    keystore: &Keystore,
    address: &str,
    password: &str,
) -> Result<Wallet, WalletError> {
    // Validate inputs
    if address.is_empty() {
        return Err(WalletError::NotFound("Empty address".to_string()));
    }

    if password.is_empty() {
        return Err(WalletError::InvalidPassword);
    }

    fn address_variants(addr: &str) -> Vec<String> {
        if addr.starts_with("0x") {
            vec![addr.to_string(), addr.trim_start_matches("0x").to_string()]
        } else {
            vec![format!("0x{}", addr), addr.to_string()]
        }
    }

    let key_variants = address_variants(address);

    let mut encrypted_data_opt: Option<&crate::encryption::EncryptedData> = None;
    for key in key_variants.iter() {
        if let Some(ed) = keystore.get_wallet(key) {
            encrypted_data_opt = Some(ed);
            break;
        }
    }

    let encrypted_data_ref =
        encrypted_data_opt.ok_or_else(|| WalletError::NotFound(address.to_string()))?;

    // Decrypt wallet data
    let decrypted = encryption::decrypt_data_zeroizing(encrypted_data_ref, password)
        .map_err(|_| WalletError::InvalidPassword)?;

    // Validate decrypted data integrity - must be valid UTF-8 TOML.
    if decrypted.is_empty() {
        return Err(WalletError::DecryptionError("Decrypted data is empty".to_string()));
    }

    const MAX_WALLET_SIZE: usize = 10 * 1024 * 1024; // 10MB max
    if decrypted.len() > MAX_WALLET_SIZE {
        return Err(WalletError::DecryptionError(
            "Decrypted wallet data exceeds maximum size".to_string(),
        ));
    };

    // Current entries are encrypted TOML. Entries written by older binaries
    // are zstd-compressed first: try the direct form, then decompress, so an
    // upgrade never locks a user out of funds or a seed phrase.
    let record = (|| -> Option<WalletStorageRecord> {
        if let Ok(plaintext) = std::str::from_utf8(&decrypted)
            && let Ok(record) = toml::from_str::<WalletStorageRecord>(plaintext)
        {
            return Some(record);
        }
        let mut decompressed = compression::decompress_data(&decrypted).ok()?;
        let parsed = std::str::from_utf8(&decompressed)
            .ok()
            .and_then(|plaintext| toml::from_str::<WalletStorageRecord>(plaintext).ok());
        zeroize::Zeroize::zeroize(&mut decompressed);
        parsed
    })();
    let Some(record) = record else {
        // `toml::de::Error` formats the offending source line, which can
        // contain key material: keep only a generic message.
        return Err(WalletError::SerializationError(
            "Failed to parse wallet data as TOML (invalid or unsupported schema)".to_string(),
        ));
    };
    let mut wallet_data = Wallet::from(record);
    wallet_data.bind_password_after_decrypt(password)?;
    // The keystore entry key is not authenticated by the AEAD: a swapped blob
    // must not be returned as the requested address (it would sign as a
    // different wallet).
    let normalized =
        if address.starts_with("0x") { address.to_string() } else { format!("0x{address}") };
    let requested = AccountAddress::from_hex_literal(&normalized)
        .map_err(|_| WalletError::NotFound(address.to_string()))?;
    if wallet_data.address != requested {
        return Err(WalletError::NotFound(format!(
            "keystore entry for {address} holds a different wallet"
        )));
    }
    Ok(wallet_data)
}

#[cfg(test)]
#[path = "../../tests/unit/wallet_test.rs"]
mod tests;
