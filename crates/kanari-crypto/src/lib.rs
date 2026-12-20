// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic gateway for the Kanari blockchain platform.
//!
//! This crate is the single integration point for cryptographic operations used by
//! Kanari. Low-level primitives are implemented in `laza-crypto` and re-exported here
//! so downstream crates do not depend on multiple crypto backends.
//!
//! ## Supported capabilities
//!
//! - **Classical ECC**: K256 (secp256k1), P256 (secp256r1), Ed25519
//! - **Post-quantum (PQC)**: ML-DSA (Dilithium-compatible), FN-DSA, SLH-DSA (SPHINCS+)
//! - **Hybrid**: classical + PQC combinations for migration paths
//! - **KEM**: ML-KEM variants exposed through the key/encapsulation API
//! - Key generation, signing/verification, encryption, wallet, and keystore operations
//!
//! ## Security notes
//!
//! - Prefer tagged addresses (`keypair.tagged_address()`) for verification to avoid
//!   ambiguous curve selection.
//! - Sensitive key material is zeroized where supported by the types.
//! - This crate does not claim absolute security; correctness depends on the full system,
//!   configuration, and runtime environment.
//!
//! ## Signing behavior (high level)
//!
//! | Curve family | Signing input | Interoperability |
//! |---|---|---|
//! | Ed25519 | Direct message (RFC-8032 style) | Standard Ed25519 ecosystems |
//! | K256 / P256 | SHA3-256 prehash (Kanari format) | Kanari-compatible implementations |
//! | ML-DSA / SLH-DSA / FN-DSA | Algorithm-native signing flow | Kanari / compatible PQC implementations |
//! | Hybrid | Per-component rules | Component-dependent |
//!
//! ## Examples
//!
//! ### Generate a keypair
//! ```rust
//! use laza_crypto::{generate_keypair, CurveType};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let keypair = generate_keypair(CurveType::Ed25519)?;
//! assert!(!keypair.address.is_empty());
//! # Ok(())
//! # }
//! ```
//!
//! ### Sign and verify (recommended)
//! ```rust
//! use laza_crypto::{generate_keypair, verify_signature, CurveType};
//! use laza_crypto::signatures::sign_message;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let keypair = generate_keypair(CurveType::K256)?;
//! let message = b"hello kanari";
//! let signature = sign_message(&keypair.private_key, message, CurveType::K256)?;
//! let valid = verify_signature(&keypair.tagged_address(), message, &signature)?;
//! assert!(valid);
//! # Ok(())
//! # }
//! ```

#[cfg(any(feature = "verus", verus_keep_ghost))]
#[allow(unused_imports)]
use vstd::prelude::*;

#[cfg(not(any(feature = "verus", verus_keep_ghost)))]
extern crate vstd as _;

pub mod compression;
pub mod encryption;
pub mod hd_wallet;
pub mod keystore;
pub mod security;
pub mod supported_curves;
#[cfg(verus_keep_ghost)]
pub mod verus_proofs;
pub mod wallet;

/// Primitives live in the separate `laza-crypto` crate; kanari-crypto is
/// the only direct consumer and re-exports them for downstream crates.
pub use laza_crypto::{hashs, keys, signatures};

// Re-export signature functionality
pub use signatures::{
    BatchVerificationItem, SignatureError, verify_batch_tagged, verify_batch_with_curve,
    verify_signature,
};

// Re-export key generation functions
pub use keys::{
    AlgorithmFamily, AlgorithmMetadata, CurveType, EncapsulationResult, KemKeyPair, KeyError,
    KeyPair, MlKemLevel, UsageProfile, decapsulate, decapsulate_with_level, encapsulate,
    encapsulate_signed, encapsulate_with_level, generate_hybrid_ed25519_dilithium3_keypair,
    generate_hybrid_k256_dilithium3_keypair, generate_keypair, generate_keypair_with_level,
    generate_mlkem_keypair, keypair_from_mnemonic, keypair_from_private_key, keypair_from_seed,
    keypair_from_seed_with_level, mlkem_keypair_from_seed, verify_encapsulation,
};

// Re-export hash functionality
pub use hashs as hash;
pub use hashs::{
    HashAlgorithm, HmacError, hash_data, hash_data_blake3, hash_data_blake3_array,
    hash_data_blake3_chunks, hash_data_blake3_chunks_array, hash_data_sha2_256,
    hash_data_sha2_256_chunks, hash_data_sha2_512, hash_data_sha2_512_chunks,
    hash_data_sha3_256_chunks, hash_data_sha3_512, hash_data_sha3_512_chunks, hash_data_shake256,
    hash_data_shake256_chunks, hash_data_shake256_custom, hash_data_shake256_custom_chunks,
    hash_data_with_algorithm, hash_data_with_algorithm_chunks, hkdf, hkdf_expand, hkdf_extract,
    hmac_with_algorithm,
};

// Re-export encryption functionality
pub use encryption::{
    DEFAULT_STREAM_CHUNK_SIZE, EncryptedData, EncryptionError, StreamDecryptingReader,
    StreamEncryptingWriter, StreamEncryptionHeader, decrypt_data, decrypt_data_zeroizing,
    decrypt_stream, decrypt_string, decrypt_string_zeroizing, encrypt_data, encrypt_stream,
    encrypt_string, secure_erase, stream_encrypting_writer,
};

// Re-export wallet functionality
pub use wallet::{
    Wallet, WalletError, check_mnemonic_exists, check_wallet_exists, get_mnemonic_addresses,
    get_selected_wallet, list_wallet_files, load_mnemonic, load_wallet, remove_mnemonic,
    save_mnemonic, save_wallet, set_selected_wallet,
};

// Re-export keystore functionality
#[cfg(windows)]
#[doc(hidden)]
pub use keystore::fuzz_eval_windows_icacls_acl;
pub use keystore::{Keystore, get_keystore_path, keystore_exists};

// Re-export security policy helpers
pub use security::{
    MAX_PASSWORD_LEN, MIN_RECOMMENDED_PASSWORD_LENGTH, get_current_timestamp, is_password_strong,
};

// Curve registry for frontends / FFI (signing curves only).
pub use supported_curves::SUPPORTED_CURVES;
