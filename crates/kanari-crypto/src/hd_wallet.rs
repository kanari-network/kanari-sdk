// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic HD-wallet path helpers.
//!
//! Paths keep a familiar BIP44-like shape as a *label only*; no BIP32 key
//! derivation is used. Every curve binds the path under a single
//! `Kanari-HD-v2` SHAKE256 domain with a per-curve label, so one path never
//! reuses scalar material across curves and no legacy derivation remains.

use bip39::{Language, Mnemonic};
use laza_crypto::keys::keypair_from_seed;
use laza_crypto::keys::{CurveType, KeyPair};
use std::collections::HashMap;
use std::sync::Mutex;
use thiserror::Error;
use zeroize::Zeroizing;

// Maximum entries in rate limiter before cleanup (prevent memory leak)
const MAX_RATE_LIMITER_ENTRIES: usize = 1000;

// Rate limiter for derivation operations
lazy_static::lazy_static! {
    static ref DERIVE_RATE_LIMITER: Mutex<HashMap<String, (usize, u64)>> = Mutex::new(HashMap::new());
}

/// Errors returned from HD wallet operations
#[derive(Error, Debug)]
pub enum HdError {
    #[error("Invalid mnemonic: {0}")]
    InvalidMnemonic(String),

    #[error("Invalid derivation path: {0}")]
    InvalidDerivationPath(String),

    #[error("Key derivation failed: {0}")]
    DerivationFailed(String),

    #[error("Rate limit exceeded: {0}")]
    RateLimitExceeded(String),
}

const HD_DOMAIN: &str = "Kanari-HD-v2";
/// Length of the domain-separated sub-seed material (SHAKE256 output).
const HD_SUBSEED_LEN: usize = 64;

/// Validate a BIP44-shaped path used only as a domain-separation label.
///
/// No BIP32 arithmetic is performed; this only rejects malformed labels.
fn validate_derivation_path(path: &str) -> Result<(), HdError> {
    let Some(components) = path.strip_prefix("m/") else {
        return Err(HdError::InvalidDerivationPath("path must start with m/".to_string()));
    };
    if components.is_empty() {
        return Err(HdError::InvalidDerivationPath("empty path".to_string()));
    }
    for component in components.split('/') {
        let index = component.strip_suffix('\'').unwrap_or(component);
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(HdError::InvalidDerivationPath(format!(
                "invalid path component: {component}"
            )));
        }
    }
    Ok(())
}

/// Derive a child private key from the mnemonic at the given derivation path
/// and return a `KeyPair` for the requested curve.
///
/// The path is a BIP44-shaped label fed into
/// `SHAKE256("Kanari-HD-v2" || 0x00 || curve || 0x00 || path || 0x00 || seed)`.
/// BIP32 scalars and all v1 domains are gone: one path never reuses key
/// material across curves.
pub fn derive_keypair_from_path(
    mnemonic_phrase: &str,
    password: &str,
    derivation_path: &str,
    curve: CurveType,
) -> Result<KeyPair, HdError> {
    validate_derivation_path(derivation_path)?;

    let mnemonic = Mnemonic::parse_in(Language::English, mnemonic_phrase)
        .map_err(|e| HdError::InvalidMnemonic(e.to_string()))?;
    let seed = Zeroizing::new(mnemonic.to_seed(password));
    let curve_label = curve.to_string();

    let material = Zeroizing::new(laza_crypto::hashs::hash_data_shake256_custom_chunks(
        &[
            HD_DOMAIN.as_bytes(),
            &[0u8],
            curve_label.as_bytes(),
            &[0u8],
            derivation_path.as_bytes(),
            &[0u8],
            seed.as_ref(),
        ],
        HD_SUBSEED_LEN,
    ));

    keypair_from_seed(material.as_ref(), curve)
        .map_err(|e| HdError::DerivationFailed(e.to_string()))
}

#[allow(clippy::items_after_test_module)]
/// Derive multiple addresses using a path template that contains `{index}`.
/// Includes rate limiting to prevent DoS attacks via repeated calls.
pub fn derive_multiple_addresses(
    mnemonic_phrase: &str,
    password: &str,
    path_template: &str,
    curve: CurveType,
    count: usize,
) -> Result<Vec<KeyPair>, HdError> {
    // Rate limiting: max 1000 derivations per 60 seconds per mnemonic
    const MAX_DERIVATIONS_PER_MINUTE: usize = 1000;
    const RATE_LIMIT_WINDOW_SECS: u64 = 60;

    let mnemonic_hash = {
        use sha3::{Digest, Sha3_256};
        let mut hasher = Sha3_256::new();
        hasher.update(mnemonic_phrase.as_bytes());
        hex::encode(hasher.finalize()) // Full 32B (64 hex) to avoid 64-bit collision
    };

    let reserved_window_start;
    {
        // Handle mutex poisoning by recovering from poisoned state
        let mut limiter = DERIVE_RATE_LIMITER.lock().unwrap_or_else(|poisoned| {
            // Recover from poisoned mutex - data is still valid
            poisoned.into_inner()
        });

        let now = crate::get_current_timestamp();

        // Cleanup expired entries if too many accumulated (prevent memory leak)
        if limiter.len() > MAX_RATE_LIMITER_ENTRIES {
            limiter.retain(|_, (_, window_start)| {
                now.saturating_sub(*window_start) < RATE_LIMIT_WINDOW_SECS * 2
            });
        }

        let (count_in_window, window_start) =
            limiter.entry(mnemonic_hash.clone()).or_insert((0, now));

        // Reset window if expired
        if now.saturating_sub(*window_start) > RATE_LIMIT_WINDOW_SECS {
            *count_in_window = 0;
            *window_start = now;
        }

        // Check rate limit
        if count_in_window.saturating_add(count) > MAX_DERIVATIONS_PER_MINUTE {
            return Err(HdError::RateLimitExceeded(format!(
                "Maximum {} derivations per {} seconds exceeded",
                MAX_DERIVATIONS_PER_MINUTE, RATE_LIMIT_WINDOW_SECS
            )));
        }

        // Reserve the quota while still holding the lock. Checking here and
        // incrementing after derivation (the old behavior) let concurrent
        // callers all pass the check before any of them recorded usage, so the
        // limit could be bypassed simply by deriving from several threads.
        // The reservation is released below if derivation fails.
        reserved_window_start = *window_start;
        *count_in_window = count_in_window.saturating_add(count);
    }

    let result = (|| -> Result<Vec<KeyPair>, HdError> {
        // Validate inputs
        if mnemonic_phrase.trim().is_empty() {
            return Err(HdError::InvalidMnemonic("Empty mnemonic phrase".to_string()));
        }

        // Password can be empty but validate it's valid UTF-8 by checking length
        if password.len() > crate::MAX_PASSWORD_LEN {
            return Err(HdError::DerivationFailed("Password too long".to_string()));
        }

        // Validate maximum count to prevent DoS via unbounded allocation
        const MAX_DERIVE_COUNT: usize = 10_000;
        if count > MAX_DERIVE_COUNT {
            return Err(HdError::DerivationFailed(format!(
                "Count exceeds maximum allowed ({})",
                MAX_DERIVE_COUNT
            )));
        }

        if !path_template.contains("{index}") {
            return Err(HdError::InvalidDerivationPath(
                "path_template must include {index}".to_string(),
            ));
        }

        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let path = path_template.replace("{index}", &i.to_string());
            let kp = derive_keypair_from_path(mnemonic_phrase, password, &path, curve)?;
            out.push(kp);
        }

        Ok(out)
    })();

    if result.is_err() {
        // Nothing was derived: release the quota reserved above.
        let mut limiter =
            DERIVE_RATE_LIMITER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((count_in_window, window_start)) = limiter.get_mut(&mnemonic_hash)
            && *window_start == reserved_window_start
        {
            // Never erase a newer window's reservations.
            *count_in_window = count_in_window.saturating_sub(count);
        }
    }

    result
}

#[cfg(test)]
#[path = "../tests/unit/hd_wallet_test.rs"]
mod tests;
