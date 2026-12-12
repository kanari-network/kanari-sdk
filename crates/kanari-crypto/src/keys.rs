// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic key generation and management
//!
//! This module handles key generation for multiple curve types (K256/secp256k1,
//! P256/secp256r1, Ed25519) and Post-Quantum Cryptography (Dilithium, SLH-DSA,
//! FN-DSA/FnDsa).
//!
//! **Quantum-Safe**: Includes NIST-standardized post-quantum algorithms.
//!
//! # ⚠️ Security Considerations
//!
//! ## Private Key Storage
//! - Private keys are stored in `Zeroizing<String>` which automatically clears memory on drop
//! - `Clone` is NOT implemented on `KeyPair` to prevent accidental key duplication
//! - Use `export_private_key_secure()` to explicitly handle private key export
//! - Private keys are **NOT serialized** by default; use `to_serializable_with_private_key()`
//!   only for encrypted storage scenarios
//!
//! ## Tagged Addresses
//! For enhanced security and reliability, use tagged addresses:
//! - Format: `\"CurveType:address\"` (e.g., `\"K256:0xabc...\"`)
//! - Prevents address ambiguity when multiple curves could apply
//! - Required for secure signature verification without timing leaks
//! - Use `tagged_address()` method to generate; use `parse_tagged_address()` to extract
//!
//! ## Hybrid Keys
//! Hybrid keys (e.g., Ed25519+Dilithium3) combine classical and post-quantum algorithms:
//! - Format: `\"CurveType:classical_pub:pqc_pub\"`
//! - Private key format: `\"kanahybrid<classical_hex>:<pqc_secret_hex>:<pqc_pub_hex>\"`
//! - Both classical and PQC signatures required for full verification
//! - Use for transition period during quantum computing threat emergence
//!
//! ## Post-Quantum Cryptography Providers
//! PQC keys use explicit provider prefixes (`kanamldsa`, `kanaslh`) so provider
//! metadata is not lost during signing.
//! - Monitor security advisories regularly
//! - Dilithium3 / ML-DSA-65 (NIST Level 3) is recommended for most use cases
//!
//! ## Mnemonic Derivation
//! All curves — classical, post-quantum, and hybrid — support deterministic
//! derivation from a BIP39 mnemonic via [`keypair_from_mnemonic`] (which uses
//! `bip39::Mnemonic`), or directly from 64 bytes of seed material via
//! [`keypair_from_seed`].
//!
//! - Every curve derives a domain-separated sub-seed with
//!   `SHAKE256("Kanari-Mnemonic-v2" || 0x00 || label || 0x00 || bip39_seed)`.
//!   No v1 domain, raw BIP39 bytes, or legacy BIP32 scalar is reused.
//! - The classical half of a hybrid key uses the same label as the standalone
//!   classical key, so both reproduce identically from one mnemonic while the
//!   PQC half stays independent. Changing a derivation domain is a coordinated
//!   wallet/address upgrade, not a silent refactor.
//! - Stored PQC secrets use the exact same format as randomly generated keys,
//!   so import, validation, signing, and verification paths work unchanged.

use bip39::Mnemonic;
use rand::TryRng;
use rand::rngs::SysRng;
use std::fmt;
use std::str::FromStr;
use thiserror::Error;
use zeroize::Zeroizing;

mod classical;
mod format;
mod hybrid;
mod kem;
mod metadata;
mod mnemonic;
mod pqc;

pub use classical::generate_ed25519_keypair;
pub use format::{
    KANAFN_DSA_PREFIX, KANAHYBRID_PREFIX, KANAMLDSA_PREFIX, KANAMLKEM_PREFIX, KANAPQC_PREFIX,
    KANARI_KEY_PREFIX, KANASLHDSA_PREFIX, extract_raw_key, format_private_key,
};
pub(super) use format::{
    MAX_FORMATTED_PRIVATE_KEY_LEN, constant_time_starts_with, secure_hex_encode,
    skip_uncompressed_point_prefix,
};
pub use hybrid::{
    generate_hybrid_ed25519_dilithium3_keypair, generate_hybrid_k256_dilithium3_keypair,
};
pub use kem::{
    EncapsulationResult, KemKeyPair, MLKEM_PRIVATE_KEY_BYTES, MLKEM_SHARED_SECRET_BYTES,
    MLKEM512_CIPHERTEXT_BYTES, MLKEM512_PUBLIC_KEY_BYTES, MLKEM768_CIPHERTEXT_BYTES,
    MLKEM768_PRIVATE_KEY_BYTES, MLKEM768_PUBLIC_KEY_BYTES, MLKEM768_SHARED_SECRET_BYTES,
    MLKEM1024_CIPHERTEXT_BYTES, MLKEM1024_PUBLIC_KEY_BYTES, MlKemLevel, decapsulate,
    decapsulate_with_level, encapsulate, encapsulate_signed, encapsulate_with_level,
    generate_keypair as generate_mlkem_keypair, generate_keypair_with_level,
    keypair_from_seed as mlkem_keypair_from_seed, keypair_from_seed_with_level,
    verify_encapsulation,
};
pub use metadata::{AlgorithmFamily, AlgorithmMetadata, UsageProfile};

use crate::signatures::ml_dsa_provider::ML_DSA_SEED_BYTES;
use crate::signatures::ml_kem_provider::ML_KEM_SEED_BYTES;

/// Supported cryptographic algorithms (Classical + Post-Quantum)
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum CurveType {
    // Classical Elliptic Curve Cryptography (ECC)
    /// Secp256k1 curve (used by Bitcoin and Ethereum)
    #[default]
    K256,

    /// Secp256r1 curve (NIST P-256)
    P256,

    /// Ed25519 curve (modern, fast signature scheme)
    Ed25519,

    // Post-Quantum Cryptography (PQC) - NIST Standards
    /// Dilithium2 - Fast, ~2.5KB signatures, NIST Level 2 security
    Dilithium2,

    /// Dilithium3 - Balanced, ~4KB signatures, NIST Level 3 security (Recommended)
    Dilithium3,

    /// Dilithium5 - Maximum security, ~5KB signatures, NIST Level 5 security
    Dilithium5,

    /// SPHINCS+ SHA256-256f-robust - Hash-based, ~50KB signatures, ultra-secure
    SphincsPlusSha256Robust,

    /// FN-DSA-512 / FnDsa-512 - compact lattice signatures, NIST Level 1
    FnDsa512,

    /// FN-DSA-1024 / FnDsa-1024 - compact lattice signatures, NIST Level 5
    FnDsa1024,

    /// ML-KEM-512 - FIPS 203 key encapsulation, NIST Level 1. KEM key,
    /// NOT a signing key (see `MlKem768`).
    MlKem512,

    /// ML-KEM-768 - FIPS 203 key encapsulation, NIST Level 3. This is a
    /// KEM key, NOT a signing key: it establishes shared secrets
    /// (`crate::keys::kem`) but cannot sign, so `sign_message` always rejects
    /// it. Use it via `generate_keypair`/`keypair_from_private_key` like
    /// the other PQC keys (same `kanamlkem` seed:pubkey format), and pair
    /// it with an ML-DSA signature key (`crate::keys::kem::encapsulate_signed`)
    /// when authentication is needed.
    MlKem768,

    /// ML-KEM-1024 - FIPS 203 key encapsulation, NIST Level 5. KEM key,
    /// NOT a signing key (see `MlKem768`).
    MlKem1024,

    // Hybrid Schemes (Classical + PQC for transition period)
    /// Ed25519 + Dilithium3 hybrid (Best of both worlds)
    Ed25519Dilithium3,

    /// K256 + Dilithium3 hybrid (Bitcoin/Ethereum compatible + quantum-safe)
    K256Dilithium3,

    /// zkLogin session identity (Google OIDC + ephemeral key). This is NOT
    /// a signing curve: there is no private key material to generate, and
    /// `sign_message` always rejects it. It exists so tagged addresses
    /// (`ZkLogin:0x...`) route to bundle verification in
    /// `verify_signature_with_curve`.
    ZkLogin,
}

impl fmt::Display for CurveType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CurveType::K256 => write!(f, "K256"),
            CurveType::P256 => write!(f, "P256"),
            CurveType::Ed25519 => write!(f, "Ed25519"),
            CurveType::Dilithium2 => write!(f, "Dilithium2"),
            CurveType::Dilithium3 => write!(f, "Dilithium3"),
            CurveType::Dilithium5 => write!(f, "Dilithium5"),
            CurveType::SphincsPlusSha256Robust => write!(f, "SphincsPlusSha256Robust"),
            // Serialized curve names stay "Falcon512"/"Falcon1024" for
            // wallet/tagged-address compatibility; parsers also accept
            // the FnDsa spellings below.
            CurveType::FnDsa512 => write!(f, "Falcon512"),
            CurveType::FnDsa1024 => write!(f, "Falcon1024"),
            CurveType::MlKem512 => write!(f, "MlKem512"),
            CurveType::MlKem768 => write!(f, "MlKem768"),
            CurveType::MlKem1024 => write!(f, "MlKem1024"),
            CurveType::Ed25519Dilithium3 => write!(f, "Ed25519Dilithium3"),
            CurveType::K256Dilithium3 => write!(f, "K256Dilithium3"),
            CurveType::ZkLogin => write!(f, "ZkLogin"),
        }
    }
}

impl std::str::FromStr for CurveType {
    type Err = KeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "K256" => Ok(CurveType::K256),
            "P256" => Ok(CurveType::P256),
            "Ed25519" => Ok(CurveType::Ed25519),
            "Dilithium2" => Ok(CurveType::Dilithium2),
            "Dilithium3" => Ok(CurveType::Dilithium3),
            "Dilithium5" => Ok(CurveType::Dilithium5),
            "SphincsPlusSha256Robust" => Ok(CurveType::SphincsPlusSha256Robust),
            "Falcon512" | "FnDsa512" | "FN-DSA-512" => Ok(CurveType::FnDsa512),
            "Falcon1024" | "FnDsa1024" | "FN-DSA-1024" => Ok(CurveType::FnDsa1024),
            "MlKem512" | "ML-KEM-512" => Ok(CurveType::MlKem512),
            "MlKem768" | "ML-KEM-768" => Ok(CurveType::MlKem768),
            "MlKem1024" | "ML-KEM-1024" => Ok(CurveType::MlKem1024),
            "Ed25519Dilithium3" => Ok(CurveType::Ed25519Dilithium3),
            "K256Dilithium3" => Ok(CurveType::K256Dilithium3),
            "ZkLogin" => Ok(CurveType::ZkLogin),
            _ => Err(KeyError::InvalidPublicKey),
        }
    }
}

impl CurveType {
    /// Returns true if this is a post-quantum algorithm
    pub fn is_post_quantum(&self) -> bool {
        matches!(
            self,
            CurveType::Dilithium2
                | CurveType::Dilithium3
                | CurveType::Dilithium5
                | CurveType::SphincsPlusSha256Robust
                | CurveType::FnDsa512
                | CurveType::FnDsa1024
                | CurveType::MlKem512
                | CurveType::MlKem768
                | CurveType::MlKem1024
                | CurveType::Ed25519Dilithium3
                | CurveType::K256Dilithium3
        )
    }

    /// Returns true if this is a hybrid scheme
    pub fn is_hybrid(&self) -> bool {
        matches!(self, CurveType::Ed25519Dilithium3 | CurveType::K256Dilithium3)
    }

    /// Get security level (1-5, where 5 is highest)
    pub fn security_level(&self) -> u8 {
        match self {
            CurveType::K256 | CurveType::P256 => 3,
            CurveType::Ed25519 => 3,
            CurveType::Dilithium2 => 4,
            CurveType::Dilithium3 => 5,
            CurveType::Dilithium5 => 5,
            CurveType::SphincsPlusSha256Robust => 5,
            CurveType::FnDsa512 => 1,
            CurveType::FnDsa1024 => 5,
            // FIPS 203 ML-KEM parameter sets are NIST categories 1/3/5.
            CurveType::MlKem512 => 1,
            CurveType::MlKem768 => 3,
            CurveType::MlKem1024 => 5,
            CurveType::Ed25519Dilithium3 => 5,
            CurveType::K256Dilithium3 => 5,
            // Session identity, not a hardness level; rank with the top tier
            // so policy gates never silently downgrade it.
            CurveType::ZkLogin => 5,
        }
    }
}

/// Key generation errors
#[derive(Error, Debug)]
pub enum KeyError {
    #[error("Invalid private key format")]
    InvalidPrivateKey,

    #[error("Invalid public key format")]
    InvalidPublicKey,

    #[error("Invalid mnemonic phrase: {0}")]
    InvalidMnemonic(String),

    #[error("Key generation failed: {0}")]
    GenerationFailed(String),
}

/// Result of key generation containing private key, public key, and address
///
/// Security: Private key is automatically zeroized when dropped.
/// Clone is intentionally not implemented to prevent key material duplication.
/// Private key is NOT serialized by default for security.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct KeyPair {
    #[serde(skip)]
    pub private_key: Zeroizing<String>,
    pub public_key: String,
    /// Optional post-quantum public key (hex) when applicable
    pub pqc_public_key: Option<String>,
    pub address: String,
    pub curve_type: CurveType,
}

impl fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyPair")
            .field("private_key", &"**REDACTED**")
            .field("public_key", &self.public_key)
            .field("address", &self.address)
            .field("curve_type", &self.curve_type)
            .finish()
    }
}

impl KeyPair {
    /// Export private key in a wrapper that zeroizes on drop
    /// Prefer this API to avoid accidental long-lived clones of secret material.
    pub fn export_private_key_secure(&self) -> Zeroizing<String> {
        Zeroizing::new(self.private_key.to_string())
    }

    /// Get public key as reference (avoid unnecessary cloning)
    pub fn get_public_key(&self) -> &str {
        &self.public_key
    }

    /// Get PQC public key if present
    pub fn get_pqc_public_key(&self) -> Option<String> {
        self.pqc_public_key.clone()
    }

    /// Get a reference to the PQC public key if present (avoids cloning)
    pub fn get_pqc_public_key_ref(&self) -> Option<&str> {
        self.pqc_public_key.as_deref()
    }

    /// Get address as reference (avoid unnecessary cloning)
    pub fn get_address(&self) -> &str {
        &self.address
    }

    /// Get a tagged address that includes curve type information
    /// Format: "curve_type:address" (e.g., "K256:0xabc123...")
    /// For hybrid keys, format is "curve_type:classical_pub:pqc_pub"
    /// This is the recommended way to store addresses for reliable curve detection
    pub fn tagged_address(&self) -> String {
        // For hybrid keys, include both classical and PQC public keys in the tag
        format!("{}:{}", self.curve_type, self.public_key)
    }

    /// Create a serializable version that includes private key (use with caution)
    /// This should only be used when explicitly needed for encrypted storage
    pub fn to_serializable_with_private_key(&self) -> serde_json::Value {
        serde_json::json!({
            "private_key": self.private_key.to_string(),
            "public_key": self.public_key,
            "address": self.address,
            "curve_type": self.curve_type,
        })
    }

    /// Parse a tagged address back into curve type and address
    /// Returns None if the address is not in tagged format
    pub fn parse_tagged_address(tagged: &str) -> Option<(CurveType, String)> {
        // Find the first colon to separate curve type from address
        // For hybrid keys, address contains ':' (format: "classical:pqc")
        // so we must use find() not split_once() to preserve the full address
        let colon_pos = tagged.find(':')?;
        let curve_str = &tagged[..colon_pos];
        let address_str = &tagged[colon_pos + 1..]; // Take everything after first colon

        let curve_type = CurveType::from_str(curve_str).ok()?;

        Some((curve_type, address_str.to_string()))
    }
}

/// Generate a keypair for the specified curve type
pub fn generate_keypair(curve_type: CurveType) -> Result<KeyPair, KeyError> {
    match curve_type {
        CurveType::K256 => classical::generate_k256_keypair(),
        CurveType::P256 => classical::generate_p256_keypair(),
        CurveType::Ed25519 => classical::generate_ed25519_keypair(),
        CurveType::Dilithium2 => pqc::generate_dilithium2_keypair(),
        CurveType::Dilithium3 => pqc::generate_dilithium3_keypair(),
        CurveType::Dilithium5 => pqc::generate_dilithium5_keypair(),
        CurveType::SphincsPlusSha256Robust => pqc::generate_sphincs_keypair(),
        CurveType::FnDsa512 => pqc::generate_fndsa512_keypair(),
        CurveType::FnDsa1024 => pqc::generate_fndsa1024_keypair(),
        CurveType::MlKem512 => pqc::generate_mlkem512_keypair(),
        CurveType::MlKem768 => pqc::generate_mlkem768_keypair(),
        CurveType::MlKem1024 => pqc::generate_mlkem1024_keypair(),
        CurveType::Ed25519Dilithium3 => hybrid::generate_hybrid_ed25519_dilithium3_keypair(),
        CurveType::K256Dilithium3 => hybrid::generate_hybrid_k256_dilithium3_keypair(),
        // No key material exists for session identities: log in to create one.
        CurveType::ZkLogin => Err(KeyError::GenerationFailed(
            "ZkLogin has no keypair to generate (OIDC session identity)".to_string(),
        )),
    }
}

/// Generate a keypair from a mnemonic phrase
pub fn keypair_from_mnemonic(phrase: &str, curve_type: CurveType) -> Result<KeyPair, KeyError> {
    classical::keypair_from_mnemonic(phrase, curve_type)
}

/// Generate a keypair deterministically from seed material.
///
/// `seed` must hold at least 64 bytes (e.g. a BIP39 seed from
/// `bip39::Mnemonic::to_seed`). Every curve derives its own domain-separated
/// sub-seed from the full seed, so the same seed always reproduces the same
/// keypair for a given curve while different curves get independent keys.
pub fn keypair_from_seed(seed: &[u8], curve_type: CurveType) -> Result<KeyPair, KeyError> {
    if seed.len() < 64 {
        return Err(KeyError::GenerationFailed(
            "Seed material must be at least 64 bytes".to_string(),
        ));
    }
    match curve_type {
        CurveType::K256 => {
            let s = mnemonic::derive_classical_seed(seed, "K256");
            classical::keypair_from_k256_raw(s.as_ref(), false)
        }
        CurveType::P256 => {
            let s = mnemonic::derive_classical_seed(seed, "P256");
            classical::keypair_from_p256_raw(s.as_ref(), false)
        }
        CurveType::Ed25519 => {
            let s = mnemonic::derive_classical_seed(seed, "Ed25519");
            classical::keypair_from_ed25519_raw(s.as_ref(), false)
        }
        CurveType::Dilithium2 => {
            let s = mnemonic::derive_mnemonic_seed(seed, "ML-DSA-44", ML_DSA_SEED_BYTES);
            pqc::dilithium2_keypair_from_seed(&s)
        }
        CurveType::Dilithium3 => {
            let s = mnemonic::derive_mnemonic_seed(seed, "ML-DSA-65", ML_DSA_SEED_BYTES);
            pqc::dilithium3_keypair_from_seed(&s)
        }
        CurveType::Dilithium5 => {
            let s = mnemonic::derive_mnemonic_seed(seed, "ML-DSA-87", ML_DSA_SEED_BYTES);
            pqc::dilithium5_keypair_from_seed(&s)
        }
        CurveType::SphincsPlusSha256Robust => {
            let s = mnemonic::derive_mnemonic_seed(
                seed,
                "SLH-DSA-SHA2-256f",
                pqc::SLH_DSA_MNEMONIC_SEED_BYTES,
            );
            pqc::sphincs_keypair_from_seed(&s)
        }
        CurveType::FnDsa512 => {
            let s =
                mnemonic::derive_mnemonic_seed(seed, "FN-DSA-512", pqc::FN_DSA_MNEMONIC_SEED_BYTES);
            pqc::fndsa512_keypair_from_seed(&s)
        }
        CurveType::FnDsa1024 => {
            let s = mnemonic::derive_mnemonic_seed(
                seed,
                "FN-DSA-1024",
                pqc::FN_DSA_MNEMONIC_SEED_BYTES,
            );
            pqc::fndsa1024_keypair_from_seed(&s)
        }
        CurveType::MlKem512 => {
            let s = mnemonic::derive_mnemonic_seed(seed, "ML-KEM-512", ML_KEM_SEED_BYTES);
            pqc::mlkem512_keypair_from_seed(&s)
        }
        CurveType::MlKem768 => {
            let s = mnemonic::derive_mnemonic_seed(seed, "ML-KEM-768", ML_KEM_SEED_BYTES);
            pqc::mlkem768_keypair_from_seed(&s)
        }
        CurveType::MlKem1024 => {
            let s = mnemonic::derive_mnemonic_seed(seed, "ML-KEM-1024", ML_KEM_SEED_BYTES);
            pqc::mlkem1024_keypair_from_seed(&s)
        }
        CurveType::Ed25519Dilithium3 => hybrid::hybrid_ed25519_dilithium3_from_seed(seed),
        CurveType::K256Dilithium3 => hybrid::hybrid_k256_dilithium3_from_seed(seed),
        CurveType::ZkLogin => Err(KeyError::GenerationFailed(
            "ZkLogin has no keypair to derive (OIDC session identity)".to_string(),
        )),
    }
}

/// Generate a keypair from a private key
pub fn keypair_from_private_key(
    private_key: &str,
    curve_type: CurveType,
) -> Result<KeyPair, KeyError> {
    if private_key.len() > MAX_FORMATTED_PRIVATE_KEY_LEN {
        return Err(KeyError::InvalidPrivateKey);
    }

    // Remove kanari prefix if present
    let raw_private_key = extract_raw_key(private_key);

    match curve_type {
        CurveType::K256 => classical::keypair_from_k256_private_key(private_key, raw_private_key),
        CurveType::P256 => classical::keypair_from_p256_private_key(private_key, raw_private_key),
        CurveType::Ed25519 => {
            classical::keypair_from_ed25519_private_key(private_key, raw_private_key)
        }
        // Post-quantum imports: require public key be stored alongside secret when possible.
        CurveType::Dilithium2
        | CurveType::Dilithium3
        | CurveType::Dilithium5
        | CurveType::SphincsPlusSha256Robust
        | CurveType::FnDsa512
        | CurveType::FnDsa1024
        | CurveType::MlKem512
        | CurveType::MlKem768
        | CurveType::MlKem1024 => {
            pqc::keypair_from_pqc_private_key(private_key, raw_private_key, curve_type)
        }
        CurveType::Ed25519Dilithium3 | CurveType::K256Dilithium3 => {
            hybrid::keypair_from_hybrid_private_key(private_key, raw_private_key, curve_type)
        }
        CurveType::ZkLogin => Err(KeyError::InvalidPrivateKey),
    }
}

/// Generate a mnemonic phrase with the specified word count
pub fn generate_mnemonic(word_count: usize) -> Result<String, KeyError> {
    let entropy_bits = match word_count {
        12 => 128,
        24 => 256,
        _ => {
            return Err(KeyError::GenerationFailed(format!(
                "Unsupported word count: {}",
                word_count
            )));
        }
    };
    let mut entropy = Zeroizing::new(vec![0u8; entropy_bits / 8]);

    SysRng
        .try_fill_bytes(&mut entropy)
        .map_err(|e| KeyError::GenerationFailed(format!("Failed to get OS randomness: {e}")))?;

    let mnemonic =
        Mnemonic::from_entropy(&entropy).map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    Ok(mnemonic.to_string())
}

/// Struct representing an imported wallet with private key, public key, and address
pub struct ImportedWallet {
    pub private_key: Zeroizing<String>,
    pub public_key: String,
    pub address: String,
}

/// Import a wallet from a seed phrase
pub fn import_from_seed_phrase(
    phrase: &str,
    curve_type: CurveType,
) -> Result<ImportedWallet, String> {
    match keypair_from_mnemonic(phrase, curve_type) {
        Ok(keypair) => Ok(ImportedWallet {
            private_key: keypair.export_private_key_secure(),
            public_key: keypair.get_public_key().to_string(),
            address: keypair.get_address().to_string(),
        }),
        Err(e) => Err(e.to_string()),
    }
}

/// Import a wallet from a private key
pub fn import_from_private_key(
    private_key: &str,
    curve_type: CurveType,
) -> Result<ImportedWallet, String> {
    match keypair_from_private_key(private_key, curve_type) {
        Ok(keypair) => Ok(ImportedWallet {
            private_key: keypair.export_private_key_secure(),
            public_key: keypair.get_public_key().to_string(),
            address: keypair.get_address().to_string(),
        }),
        Err(e) => Err(e.to_string()),
    }
}
