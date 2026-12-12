// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Key Encapsulation Mechanism (KEM) support.
//!
//! ML-KEM (FIPS 203) via [`crate::signatures::ml_kem_provider`], all
//! three parameter sets (512/768/1024) through [`MlKemLevel`]; the
//! unparameterized helpers default to ML-KEM-768. This replaces the
//! former X25519 pseudo-KEM (raw ECDH with no KEM transform, KDF, or
//! implicit rejection, and Shor-vulnerable) — a breaking change:
//! private keys are 64-byte seeds at every level, and tampered
//! ciphertexts decapsulate to a pseudorandom secret instead of erroring
//! (FIPS 203 implicit rejection).
//!
//! [`encapsulate_signed`] additionally authenticates an encapsulation with
//! an ML-DSA-65 signature over the ciphertext bound to the recipient key,
//! for applications that need authenticated key establishment.

use std::fmt;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::SignatureError;
use crate::keys::CurveType;
use crate::signatures::ml_dsa_provider::{sign_mldsa65, verify_mldsa65};
use crate::signatures::ml_kem_provider::{
    ML_KEM_512_CIPHERTEXT_BYTES, ML_KEM_512_PUBLIC_KEY_BYTES, ML_KEM_768_CIPHERTEXT_BYTES,
    ML_KEM_768_PUBLIC_KEY_BYTES, ML_KEM_1024_CIPHERTEXT_BYTES, ML_KEM_1024_PUBLIC_KEY_BYTES,
    ML_KEM_SEED_BYTES, ML_KEM_SHARED_SECRET_BYTES, decapsulate_mlkem512, decapsulate_mlkem768,
    decapsulate_mlkem1024, encapsulate_mlkem512, encapsulate_mlkem768, encapsulate_mlkem1024,
    generate_mlkem512_keypair_bytes, generate_mlkem768_keypair_bytes,
    generate_mlkem1024_keypair_bytes, mlkem512_keypair_from_seed as mlkem512_bytes_from_seed,
    mlkem768_keypair_from_seed as mlkem768_bytes_from_seed,
    mlkem1024_keypair_from_seed as mlkem1024_bytes_from_seed,
};

pub const MLKEM512_PUBLIC_KEY_BYTES: usize = ML_KEM_512_PUBLIC_KEY_BYTES;
pub const MLKEM512_CIPHERTEXT_BYTES: usize = ML_KEM_512_CIPHERTEXT_BYTES;
pub const MLKEM768_PUBLIC_KEY_BYTES: usize = ML_KEM_768_PUBLIC_KEY_BYTES;
pub const MLKEM768_CIPHERTEXT_BYTES: usize = ML_KEM_768_CIPHERTEXT_BYTES;
pub const MLKEM1024_PUBLIC_KEY_BYTES: usize = ML_KEM_1024_PUBLIC_KEY_BYTES;
pub const MLKEM1024_CIPHERTEXT_BYTES: usize = ML_KEM_1024_CIPHERTEXT_BYTES;
pub const MLKEM_PRIVATE_KEY_BYTES: usize = ML_KEM_SEED_BYTES;
pub const MLKEM768_PRIVATE_KEY_BYTES: usize = ML_KEM_SEED_BYTES;
pub const MLKEM_SHARED_SECRET_BYTES: usize = ML_KEM_SHARED_SECRET_BYTES;
pub const MLKEM768_SHARED_SECRET_BYTES: usize = ML_KEM_SHARED_SECRET_BYTES;

/// FIPS 203 ML-KEM parameter set. All sets share the 64-byte seed and
/// 32-byte shared-secret formats; only key/ciphertext sizes differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlKemLevel {
    MlKem512,
    MlKem768,
    MlKem1024,
}

impl MlKemLevel {
    #[must_use]
    pub const fn public_key_bytes(self) -> usize {
        match self {
            Self::MlKem512 => MLKEM512_PUBLIC_KEY_BYTES,
            Self::MlKem768 => MLKEM768_PUBLIC_KEY_BYTES,
            Self::MlKem1024 => MLKEM1024_PUBLIC_KEY_BYTES,
        }
    }

    #[must_use]
    pub const fn ciphertext_bytes(self) -> usize {
        match self {
            Self::MlKem512 => MLKEM512_CIPHERTEXT_BYTES,
            Self::MlKem768 => MLKEM768_CIPHERTEXT_BYTES,
            Self::MlKem1024 => MLKEM1024_CIPHERTEXT_BYTES,
        }
    }

    /// Wallet curve type carrying keys of this level.
    #[must_use]
    pub const fn curve_type(self) -> CurveType {
        match self {
            Self::MlKem512 => CurveType::MlKem512,
            Self::MlKem768 => CurveType::MlKem768,
            Self::MlKem1024 => CurveType::MlKem1024,
        }
    }
}

/// ML-KEM-768 keypair. The private key is the 64-byte FIPS 203 seed,
/// zeroized on drop and redacted in `Debug`.
pub struct KemKeyPair {
    pub private_key: Zeroizing<Vec<u8>>,
    pub public_key: Vec<u8>,
}

impl fmt::Debug for KemKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KemKeyPair")
            .field("private_key", &"<redacted>")
            .field("public_key", &self.public_key)
            .finish()
    }
}

/// One encapsulation: ML-KEM ciphertext plus the established shared
/// secret (redacted in `Debug`, zeroized on drop).
pub struct EncapsulationResult {
    pub ciphertext: Vec<u8>,
    pub shared_secret: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for EncapsulationResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncapsulationResult")
            .field("ciphertext", &self.ciphertext)
            .field("shared_secret", &"<redacted>")
            .finish()
    }
}

/// Generate a fresh keypair at `level` from OS randomness.
pub fn generate_keypair_with_level(level: MlKemLevel) -> Result<KemKeyPair, SignatureError> {
    let (public_key, private_key) = match level {
        MlKemLevel::MlKem512 => generate_mlkem512_keypair_bytes()?,
        MlKemLevel::MlKem768 => generate_mlkem768_keypair_bytes()?,
        MlKemLevel::MlKem1024 => generate_mlkem1024_keypair_bytes()?,
    };
    Ok(KemKeyPair { private_key, public_key })
}

/// Deterministic keypair at `level` from a 64-byte FIPS 203 seed.
pub fn keypair_from_seed_with_level(
    level: MlKemLevel,
    seed: &[u8],
) -> Result<KemKeyPair, SignatureError> {
    let (public_key, private_key) = match level {
        MlKemLevel::MlKem512 => mlkem512_bytes_from_seed(seed)?,
        MlKemLevel::MlKem768 => mlkem768_bytes_from_seed(seed)?,
        MlKemLevel::MlKem1024 => mlkem1024_bytes_from_seed(seed)?,
    };
    Ok(KemKeyPair { private_key, public_key })
}

/// Encapsulate a shared secret to a recipient's public key at `level`.
pub fn encapsulate_with_level(
    level: MlKemLevel,
    recipient_public_key: &[u8],
) -> Result<EncapsulationResult, SignatureError> {
    let (ciphertext, shared_secret) = match level {
        MlKemLevel::MlKem512 => encapsulate_mlkem512(recipient_public_key)?,
        MlKemLevel::MlKem768 => encapsulate_mlkem768(recipient_public_key)?,
        MlKemLevel::MlKem1024 => encapsulate_mlkem1024(recipient_public_key)?,
    };
    Ok(EncapsulationResult { ciphertext, shared_secret })
}

/// Decapsulate at `level` using the 64-byte seed private key. The level
/// must be named explicitly: seeds are 64 bytes at every level, so the
/// level cannot be inferred from the seed. Length-malformed ciphertexts
/// are rejected; well-formed but tampered ciphertexts yield a
/// pseudorandom secret (implicit rejection), never the original secret.
pub fn decapsulate_with_level(
    level: MlKemLevel,
    private_key: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    match level {
        MlKemLevel::MlKem512 => decapsulate_mlkem512(private_key, ciphertext),
        MlKemLevel::MlKem768 => decapsulate_mlkem768(private_key, ciphertext),
        MlKemLevel::MlKem1024 => decapsulate_mlkem1024(private_key, ciphertext),
    }
}

/// Generate a fresh ML-KEM-768 keypair from OS randomness.
pub fn generate_keypair() -> Result<KemKeyPair, SignatureError> {
    generate_keypair_with_level(MlKemLevel::MlKem768)
}

/// Deterministic ML-KEM-768 keypair from a 64-byte FIPS 203 seed.
pub fn keypair_from_seed(seed: &[u8]) -> Result<KemKeyPair, SignatureError> {
    keypair_from_seed_with_level(MlKemLevel::MlKem768, seed)
}

/// Encapsulate a shared secret to a recipient's ML-KEM-768 public key.
pub fn encapsulate(recipient_public_key: &[u8]) -> Result<EncapsulationResult, SignatureError> {
    encapsulate_with_level(MlKemLevel::MlKem768, recipient_public_key)
}

/// Decapsulate an ML-KEM-768 ciphertext using the 64-byte seed private key.
pub fn decapsulate(
    private_key: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<[u8; 32]>, SignatureError> {
    decapsulate_with_level(MlKemLevel::MlKem768, private_key, ciphertext)
}

/// Domain separator for signed encapsulations.
const SIGNED_ENCAP_DOMAIN: &[u8] = b"kanari-mlkem768-encap-v1";

fn signed_encap_message(recipient_public_key: &[u8], ciphertext: &[u8]) -> Vec<u8> {
    // Recipient key enters fixed-width (SHA-256) so the variable-length
    // ciphertext suffix stays unambiguous.
    let mut message = Vec::with_capacity(SIGNED_ENCAP_DOMAIN.len() + 32 + ciphertext.len());
    message.extend_from_slice(SIGNED_ENCAP_DOMAIN);
    message.extend_from_slice(&Sha256::digest(recipient_public_key));
    message.extend_from_slice(ciphertext);
    message
}

/// Encapsulate to `recipient_public_key` and sign the ciphertext with an
/// ML-DSA-65 seed (32 bytes). Returns the encapsulation and signature.
pub fn encapsulate_signed(
    recipient_public_key: &[u8],
    signer_seed: &[u8],
) -> Result<(EncapsulationResult, Vec<u8>), SignatureError> {
    let encapsulation = encapsulate(recipient_public_key)?;
    let message = signed_encap_message(recipient_public_key, &encapsulation.ciphertext);
    let signature = sign_mldsa65(signer_seed, &message)?;
    Ok((encapsulation, signature))
}

/// Verify a signed encapsulation: `signer_public_key` (ML-DSA-65) must
/// have signed `ciphertext` bound to `recipient_public_key`.
pub fn verify_encapsulation(
    recipient_public_key: &[u8],
    ciphertext: &[u8],
    signature: &[u8],
    signer_public_key: &[u8],
) -> Result<bool, SignatureError> {
    let message = signed_encap_message(recipient_public_key, ciphertext);
    verify_mldsa65(signer_public_key, &message, signature)
}
