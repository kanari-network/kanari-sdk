// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use laza_crypto::keys::{
    LAZA_KEY_PREFIX, LAZAFN_DSA_PREFIX, LAZAHYBRID_PREFIX, LAZAMLDSA_PREFIX, LAZAMLKEM_PREFIX,
    LAZAPQC_PREFIX, LAZASLHDSA_PREFIX,
};

use super::WalletError;

pub(super) fn validate_wallet_secret_inputs(
    private_key: &str,
    password: &str,
) -> Result<(), WalletError> {
    validate_storage_password(password)?;

    if private_key.is_empty() {
        return Err(WalletError::EncryptionError("Empty private key not allowed".to_string()));
    }

    Ok(())
}

pub(super) fn validate_storage_password(password: &str) -> Result<(), WalletError> {
    if password.is_empty() {
        return Err(WalletError::EncryptionError("Empty password not allowed".to_string()));
    }

    if password.len() < crate::MIN_RECOMMENDED_PASSWORD_LENGTH {
        return Err(WalletError::EncryptionError(format!(
            "Password must be at least {} characters long",
            crate::MIN_RECOMMENDED_PASSWORD_LENGTH
        )));
    }

    if !crate::is_password_strong(password) {
        return Err(WalletError::EncryptionError(format!(
            "Password does not meet strength requirements ({}+ chars, mixed case, digits, special chars)",
            crate::MIN_RECOMMENDED_PASSWORD_LENGTH
        )));
    }

    Ok(())
}

pub(super) fn format_wallet_private_key(private_key: &str) -> String {
    // Already formatted (LAZA prefix): keep as-is so stored keys
    // round-trip unchanged. Bare keys get the LAZA prefix, matching
    // laza-crypto's own formatting.
    const KNOWN_PREFIXES: &[&str] = &[
        LAZAFN_DSA_PREFIX,
        LAZAHYBRID_PREFIX,
        LAZAMLDSA_PREFIX,
        LAZAMLKEM_PREFIX,
        LAZAPQC_PREFIX,
        LAZA_KEY_PREFIX,
        LAZASLHDSA_PREFIX,
    ];
    if KNOWN_PREFIXES.iter().any(|prefix| private_key.starts_with(prefix)) {
        private_key.to_string()
    } else {
        format!("{}{}", LAZA_KEY_PREFIX, private_key)
    }
}
