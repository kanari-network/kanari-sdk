// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Argon2 password hashing (memory-hard, quantum-resistant).
//!
//! This module is the single home for Argon2 usage in the crate: wallet
//! encryption (`encryption.rs`) and backup HMAC derivation (`backup.rs`)
//! derive raw keys through [`derive_key_argon2id`] with these profiles,
//! and PHC password hashing below uses the same production profile.

use argon2::{
    Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version,
    password_hash::phc::PasswordHash,
};
use zeroize::Zeroizing;

/// Production Argon2id profile shared by wallet encryption, backup HMAC
/// derivation, and password hashing (46 MiB, t=3, p=4, 32-byte output).
pub(crate) fn production_params() -> Result<Params, argon2::Error> {
    Params::new(47104, 3, 4, Some(32))
}

/// Parameters per encrypted-data version. Version 1 is the legacy profile
/// (46 MiB, t=3, p=1) kept only to derive keys for decrypting data written
/// before the p=4 hardening; every other version uses production params.
pub(crate) fn argon2_params_for_version(version: u32) -> Result<Params, argon2::Error> {
    match version {
        1 => Params::new(47104, 3, 1, Some(32)),
        _ => production_params(),
    }
}

/// Derive a 32-byte key with Argon2id from `password` and `salt`.
pub(crate) fn derive_key_argon2id(
    password: &[u8],
    salt: &[u8],
    params: Params,
) -> Result<Zeroizing<Vec<u8>>, argon2::Error> {
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut output = vec![0u8; 32];
    argon2.hash_password_into(password, salt, &mut output)?;
    Ok(Zeroizing::new(output))
}

/// Hash a password with Argon2id (production params).
#[must_use]
pub fn hash_password(password: &[u8]) -> String {
    let params = production_params().expect("argon2 production params are valid");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    // Fail loud instead of silently returning an empty hash: a hashing
    // failure here is catastrophic (broken RNG/params), never a valid
    // credential to store.
    argon2.hash_password(password).map(|h| h.to_string()).expect("argon2 password hashing failed")
}

/// Verify a password against an Argon2 hash.
pub fn verify_password(password: &[u8], hash: &str) -> bool {
    let parsed = match PasswordHash::new(hash) {
        Ok(h) => h,
        Err(_) => return false,
    };
    Argon2::default().verify_password(password, &parsed).is_ok()
}
