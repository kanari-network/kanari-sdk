// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use sha3::{Digest, Sha3_256};
use zeroize::Zeroizing;

use crate::signatures::fn_dsa_provider::{
    generate_fndsa512_keypair_bytes, generate_fndsa512_keypair_bytes_from_seed,
    generate_fndsa1024_keypair_bytes, generate_fndsa1024_keypair_bytes_from_seed,
    validate_fndsa512_secret_public, validate_fndsa1024_secret_public,
};
use crate::signatures::ml_dsa_provider::{
    ML_DSA_44_PUBLIC_KEY_BYTES, ML_DSA_65_PUBLIC_KEY_BYTES, ML_DSA_87_PUBLIC_KEY_BYTES,
    ML_DSA_SEED_BYTES, derive_mldsa44_public_key, derive_mldsa65_public_key,
    derive_mldsa87_public_key, generate_mldsa44_keypair_bytes, generate_mldsa65_keypair_bytes,
    generate_mldsa87_keypair_bytes,
};
use crate::signatures::ml_kem_provider::{
    ML_KEM_512_PUBLIC_KEY_BYTES, ML_KEM_768_PUBLIC_KEY_BYTES, ML_KEM_1024_PUBLIC_KEY_BYTES,
    ML_KEM_SEED_BYTES, derive_mlkem512_public_key, derive_mlkem768_public_key,
    derive_mlkem1024_public_key, generate_mlkem512_keypair_bytes, generate_mlkem768_keypair_bytes,
    generate_mlkem1024_keypair_bytes, mlkem512_keypair_from_seed as mlkem512_bytes_from_seed,
    mlkem768_keypair_from_seed as mlkem768_keypair_bytes_from_seed,
    mlkem1024_keypair_from_seed as mlkem1024_bytes_from_seed,
};
#[cfg(feature = "slh-dsa")]
use crate::signatures::slh_dsa_provider::{
    generate_slh_dsa_sha2_256f_keypair_bytes, validate_slh_dsa_sha2_256f_secret_public,
};

use super::{
    CurveType, KANAFN_DSA_PREFIX, KANAMLDSA_PREFIX, KANAMLKEM_PREFIX, KANAPQC_PREFIX,
    KANASLHDSA_PREFIX, KeyError, KeyPair, secure_hex_encode,
};

pub(super) fn generate_dilithium2_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) =
        generate_mldsa44_keypair_bytes().map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::Dilithium2, true, KANAMLDSA_PREFIX)
}

pub(super) fn generate_dilithium3_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) =
        generate_mldsa65_keypair_bytes().map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::Dilithium3, true, KANAMLDSA_PREFIX)
}

pub(super) fn generate_dilithium5_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) =
        generate_mldsa87_keypair_bytes().map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::Dilithium5, true, KANAMLDSA_PREFIX)
}

pub(super) fn generate_sphincs_keypair() -> Result<KeyPair, KeyError> {
    #[cfg(feature = "slh-dsa")]
    {
        let (public_key, secret_key) = generate_slh_dsa_sha2_256f_keypair_bytes()
            .map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
        pqc_keypair_from_parts(
            &public_key,
            &secret_key,
            CurveType::SphincsPlusSha256Robust,
            false,
            super::KANASLHDSA_PREFIX,
        )
    }

    #[cfg(not(feature = "slh-dsa"))]
    {
        Err(KeyError::GenerationFailed(
            "SphincsPlusSha256Robust requires slh-dsa or pqc feature".to_string(),
        ))
    }
}

pub(super) fn generate_fndsa512_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) =
        generate_fndsa512_keypair_bytes().map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::FnDsa512, true, KANAFN_DSA_PREFIX)
}

pub(super) fn generate_fndsa1024_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) = generate_fndsa1024_keypair_bytes()
        .map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::FnDsa1024, true, KANAFN_DSA_PREFIX)
}

pub(super) fn generate_mlkem512_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) =
        generate_mlkem512_keypair_bytes().map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::MlKem512, true, KANAMLKEM_PREFIX)
}

pub(super) fn generate_mlkem768_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) =
        generate_mlkem768_keypair_bytes().map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::MlKem768, true, KANAMLKEM_PREFIX)
}

pub(super) fn generate_mlkem1024_keypair() -> Result<KeyPair, KeyError> {
    let (public_key, secret_key) = generate_mlkem1024_keypair_bytes()
        .map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::MlKem1024, true, KANAMLKEM_PREFIX)
}

/// Provider derivation used by the ML-KEM seed helpers below: 64-byte
/// seed in, `(public key, secret seed)` out.
type MlkemDeriveFn = fn(&[u8]) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>), crate::SignatureError>;

fn mlkem_keypair_from_seed_with(
    seed: &[u8],
    curve_type: CurveType,
    derive: MlkemDeriveFn,
) -> Result<KeyPair, KeyError> {
    if seed.len() != ML_KEM_SEED_BYTES {
        return Err(KeyError::InvalidPrivateKey);
    }
    let (public_key, secret_key) =
        derive(seed).map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, curve_type, true, KANAMLKEM_PREFIX)
}

/// Deterministically build an ML-KEM-512 keypair from a 64-byte FIPS 203 seed.
///
/// The stored secret is the seed itself, identical in format to randomly
/// generated keys, so import/validation paths work unchanged.
pub(super) fn mlkem512_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    mlkem_keypair_from_seed_with(seed, CurveType::MlKem512, mlkem512_bytes_from_seed)
}

/// Deterministically build an ML-KEM-768 keypair from a 64-byte FIPS 203 seed.
pub(super) fn mlkem768_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    mlkem_keypair_from_seed_with(seed, CurveType::MlKem768, mlkem768_keypair_bytes_from_seed)
}

/// Deterministically build an ML-KEM-1024 keypair from a 64-byte FIPS 203 seed.
pub(super) fn mlkem1024_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    mlkem_keypair_from_seed_with(seed, CurveType::MlKem1024, mlkem1024_bytes_from_seed)
}

/// Seed length required by [`sphincs_keypair_from_seed`]: three 32-byte
/// components (sk_seed || sk_prf || pk_seed) for SLH-DSA-SHA2-256f.
pub(super) const SLH_DSA_MNEMONIC_SEED_BYTES: usize = 96;

/// Seed length fed to the FnDsa deterministic key generator (absorbed into
/// SHAKE256 internally; matches the 48-byte seed used by random generation).
pub(super) const FN_DSA_MNEMONIC_SEED_BYTES: usize = 48;

/// Deterministically build a Dilithium2 (ML-DSA-44) keypair from a 32-byte seed.
///
/// The stored secret is the seed itself, identical in format to randomly
/// generated keys, so import/validation paths work unchanged.
pub(super) fn dilithium2_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    if seed.len() != ML_DSA_SEED_BYTES {
        return Err(KeyError::InvalidPrivateKey);
    }
    let public_key = derive_mldsa44_public_key(seed).map_err(|_| KeyError::InvalidPrivateKey)?;
    pqc_keypair_from_parts(&public_key, seed, CurveType::Dilithium2, true, KANAMLDSA_PREFIX)
}

/// Deterministically build a Dilithium3 (ML-DSA-65) keypair from a 32-byte seed.
pub(super) fn dilithium3_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    if seed.len() != ML_DSA_SEED_BYTES {
        return Err(KeyError::InvalidPrivateKey);
    }
    let public_key = derive_mldsa65_public_key(seed).map_err(|_| KeyError::InvalidPrivateKey)?;
    pqc_keypair_from_parts(&public_key, seed, CurveType::Dilithium3, true, KANAMLDSA_PREFIX)
}

/// Deterministically build a Dilithium5 (ML-DSA-87) keypair from a 32-byte seed.
pub(super) fn dilithium5_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    if seed.len() != ML_DSA_SEED_BYTES {
        return Err(KeyError::InvalidPrivateKey);
    }
    let public_key = derive_mldsa87_public_key(seed).map_err(|_| KeyError::InvalidPrivateKey)?;
    pqc_keypair_from_parts(&public_key, seed, CurveType::Dilithium5, true, KANAMLDSA_PREFIX)
}

/// Deterministically build an SLH-DSA-SHA2-256f keypair from a 96-byte seed.
///
/// The seed is split into sk_seed || sk_prf || pk_seed (32 bytes each) and fed
/// to the FIPS-205 internal key generation. The stored secret is the full
/// 128-byte private key, identical in format to randomly generated keys.
#[cfg(feature = "slh-dsa")]
pub(super) fn sphincs_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    use slh_dsa::{Sha2_256f, SigningKey, signature::Keypair as _};

    if seed.len() != SLH_DSA_MNEMONIC_SEED_BYTES {
        return Err(KeyError::InvalidPrivateKey);
    }
    let signing_key =
        SigningKey::<Sha2_256f>::slh_keygen_internal(&seed[0..32], &seed[32..64], &seed[64..96]);
    let public_key = signing_key.verifying_key().to_bytes();
    let secret_key = signing_key.to_bytes();
    pqc_keypair_from_parts(
        public_key.as_slice(),
        secret_key.as_slice(),
        CurveType::SphincsPlusSha256Robust,
        false,
        KANASLHDSA_PREFIX,
    )
}

#[cfg(not(feature = "slh-dsa"))]
pub(super) fn sphincs_keypair_from_seed(_seed: &[u8]) -> Result<KeyPair, KeyError> {
    Err(KeyError::GenerationFailed(
        "SphincsPlusSha256Robust requires slh-dsa or pqc feature".to_string(),
    ))
}

/// Deterministically build an FN-DSA-512 keypair from caller-supplied seed bytes.
///
/// The seed is absorbed into SHAKE256 by the provider; pass at least 32 bytes
/// of domain-separated entropy. The stored secret is the full FnDsa private
/// key, identical in format to randomly generated keys.
pub(super) fn fndsa512_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    if seed.is_empty() {
        return Err(KeyError::InvalidPrivateKey);
    }
    let (public_key, secret_key) = generate_fndsa512_keypair_bytes_from_seed(seed)
        .map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::FnDsa512, true, KANAFN_DSA_PREFIX)
}

/// Deterministically build an FN-DSA-1024 keypair from caller-supplied seed bytes.
pub(super) fn fndsa1024_keypair_from_seed(seed: &[u8]) -> Result<KeyPair, KeyError> {
    if seed.is_empty() {
        return Err(KeyError::InvalidPrivateKey);
    }
    let (public_key, secret_key) = generate_fndsa1024_keypair_bytes_from_seed(seed)
        .map_err(|e| KeyError::GenerationFailed(e.to_string()))?;
    pqc_keypair_from_parts(&public_key, &secret_key, CurveType::FnDsa1024, true, KANAFN_DSA_PREFIX)
}

pub(super) fn keypair_from_pqc_private_key(
    private_key: &str,
    raw_private_key: &str,
    curve_type: CurveType,
) -> Result<KeyPair, KeyError> {
    let raw_for_pqc = raw_private_key.strip_prefix(KANAMLDSA_PREFIX).unwrap_or(raw_private_key);
    let raw_for_pqc = raw_for_pqc.strip_prefix(KANASLHDSA_PREFIX).unwrap_or(raw_for_pqc);
    let raw_for_pqc = raw_for_pqc.strip_prefix(KANAFN_DSA_PREFIX).unwrap_or(raw_for_pqc);
    let raw_for_pqc = raw_for_pqc.strip_prefix(KANAMLKEM_PREFIX).unwrap_or(raw_for_pqc);
    let raw_for_pqc = raw_for_pqc.strip_prefix(KANAPQC_PREFIX).unwrap_or(raw_for_pqc);
    let Some((secret_hex, public_key_hex)) = raw_for_pqc.split_once(':') else {
        return Err(KeyError::InvalidPrivateKey);
    };

    let secret_bytes = hex::decode(secret_hex).map_err(|_| KeyError::InvalidPrivateKey)?;
    let public_key_bytes = hex::decode(public_key_hex).map_err(|_| KeyError::InvalidPrivateKey)?;
    validate_pqc_secret_and_public(&secret_bytes, &public_key_bytes, curve_type)?;
    let address = match curve_type {
        CurveType::Dilithium2 | CurveType::Dilithium3 | CurveType::Dilithium5 => {
            address_from_pqc_public_key_bytes(&public_key_bytes)
        }
        CurveType::SphincsPlusSha256Robust => address_from_pqc_public_key_hex(public_key_hex),
        CurveType::FnDsa512
        | CurveType::FnDsa1024
        | CurveType::MlKem512
        | CurveType::MlKem768
        | CurveType::MlKem1024 => address_from_pqc_public_key_bytes(&public_key_bytes),
        _ => return Err(KeyError::InvalidPrivateKey),
    };
    let formatted_private_key = if private_key.starts_with(KANAMLDSA_PREFIX)
        || private_key.starts_with(KANASLHDSA_PREFIX)
        || private_key.starts_with(KANAFN_DSA_PREFIX)
        || private_key.starts_with(KANAMLKEM_PREFIX)
        || private_key.starts_with(KANAPQC_PREFIX)
    {
        private_key.to_string()
    } else {
        format!("{}{}", KANAPQC_PREFIX, raw_for_pqc)
    };

    Ok(KeyPair {
        private_key: Zeroizing::new(formatted_private_key),
        public_key: public_key_hex.to_string(),
        pqc_public_key: Some(public_key_hex.to_string()),
        address,
        curve_type,
    })
}

pub(super) fn validate_pqc_secret_and_public(
    secret_bytes: &[u8],
    public_key_bytes: &[u8],
    curve_type: CurveType,
) -> Result<(), KeyError> {
    let expected_public_key_len = match curve_type {
        CurveType::Dilithium2 => ML_DSA_44_PUBLIC_KEY_BYTES,
        CurveType::Dilithium3 => ML_DSA_65_PUBLIC_KEY_BYTES,
        CurveType::Dilithium5 => ML_DSA_87_PUBLIC_KEY_BYTES,
        CurveType::SphincsPlusSha256Robust => {
            return validate_slh_dsa_secret_public(secret_bytes, public_key_bytes);
        }
        CurveType::FnDsa512 => {
            return validate_fndsa512_secret_public(secret_bytes, public_key_bytes)
                .map_err(|_| KeyError::InvalidPrivateKey);
        }
        CurveType::FnDsa1024 => {
            return validate_fndsa1024_secret_public(secret_bytes, public_key_bytes)
                .map_err(|_| KeyError::InvalidPrivateKey);
        }
        CurveType::MlKem512 => ML_KEM_512_PUBLIC_KEY_BYTES,
        CurveType::MlKem768 => ML_KEM_768_PUBLIC_KEY_BYTES,
        CurveType::MlKem1024 => ML_KEM_1024_PUBLIC_KEY_BYTES,
        _ => return Err(KeyError::InvalidPrivateKey),
    };

    if public_key_bytes.len() != expected_public_key_len {
        return Err(KeyError::InvalidPrivateKey);
    }

    let derived_public_key = match curve_type {
        CurveType::Dilithium2 => {
            derive_mldsa44_public_key(secret_bytes).map_err(|_| KeyError::InvalidPrivateKey)
        }
        CurveType::Dilithium3 => {
            derive_mldsa65_public_key(secret_bytes).map_err(|_| KeyError::InvalidPrivateKey)
        }
        CurveType::Dilithium5 => {
            derive_mldsa87_public_key(secret_bytes).map_err(|_| KeyError::InvalidPrivateKey)
        }
        CurveType::MlKem512 => {
            derive_mlkem512_public_key(secret_bytes).map_err(|_| KeyError::InvalidPrivateKey)
        }
        CurveType::MlKem768 => {
            derive_mlkem768_public_key(secret_bytes).map_err(|_| KeyError::InvalidPrivateKey)
        }
        CurveType::MlKem1024 => {
            derive_mlkem1024_public_key(secret_bytes).map_err(|_| KeyError::InvalidPrivateKey)
        }
        _ => return Err(KeyError::InvalidPrivateKey),
    }?;

    if derived_public_key.as_slice() != public_key_bytes {
        return Err(KeyError::InvalidPrivateKey);
    }

    Ok(())
}

fn validate_slh_dsa_secret_public(
    secret_bytes: &[u8],
    public_key_bytes: &[u8],
) -> Result<(), KeyError> {
    #[cfg(feature = "slh-dsa")]
    {
        validate_slh_dsa_sha2_256f_secret_public(secret_bytes, public_key_bytes)
            .map_err(|_| KeyError::InvalidPrivateKey)
    }

    #[cfg(not(feature = "slh-dsa"))]
    {
        let _ = (secret_bytes, public_key_bytes);
        Err(KeyError::InvalidPrivateKey)
    }
}

fn pqc_keypair_from_parts(
    public_key: &[u8],
    secret_key: &[u8],
    curve_type: CurveType,
    hash_public_key_bytes: bool,
    private_key_prefix: &str,
) -> Result<KeyPair, KeyError> {
    let public_key_hex = hex::encode(public_key);
    let address = if hash_public_key_bytes {
        address_from_pqc_public_key_bytes(public_key)
    } else {
        address_from_pqc_public_key_hex(&public_key_hex)
    };
    let raw_private_key = secure_hex_encode(secret_key);
    let private_key = format!("{}{}:{}", private_key_prefix, *raw_private_key, public_key_hex);

    Ok(KeyPair {
        private_key: Zeroizing::new(private_key),
        public_key: public_key_hex.clone(),
        pqc_public_key: Some(public_key_hex),
        address,
        curve_type,
    })
}

fn address_from_pqc_public_key_bytes(public_key: &[u8]) -> String {
    let mut hasher = Sha3_256::new();
    hasher.update(public_key);
    format!("0x{}", hex::encode(hasher.finalize()))
}

fn address_from_pqc_public_key_hex(public_key_hex: &str) -> String {
    let mut hasher = Sha3_256::new();
    hasher.update(public_key_hex.as_bytes());
    format!("0x{}", hex::encode(hasher.finalize()))
}
