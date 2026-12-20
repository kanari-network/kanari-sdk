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

    if !crate::security::recommended_password_length_ok(password.len()) {
        return Err(WalletError::EncryptionError(format!(
            "Password must be between {} and {} characters long",
            crate::MIN_RECOMMENDED_PASSWORD_LENGTH,
            crate::MAX_PASSWORD_LEN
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_storage_password_rejects_empty() {
        let err = validate_storage_password("").unwrap_err();
        assert!(matches!(err, WalletError::EncryptionError(_)));
    }

    #[test]
    fn validate_storage_password_rejects_short() {
        let err = validate_storage_password("Ab1!short").unwrap_err();
        assert!(matches!(err, WalletError::EncryptionError(_)));
    }

    #[test]
    fn validate_storage_password_rejects_weak_but_long() {
        let err = validate_storage_password("alllowercasealllowercase").unwrap_err();
        assert!(matches!(err, WalletError::EncryptionError(_)));
    }

    #[test]
    fn validate_storage_password_accepts_strong() {
        assert!(validate_storage_password("ValidPass123!xY9").is_ok());
    }

    #[test]
    fn validate_wallet_secret_inputs_rejects_empty_private_key() {
        let err = validate_wallet_secret_inputs("", "ValidPass123!xY9").unwrap_err();
        assert!(matches!(err, WalletError::EncryptionError(_)));
    }

    #[test]
    fn validate_wallet_secret_inputs_rejects_bad_password() {
        let err = validate_wallet_secret_inputs("0xdeadbeef", "short").unwrap_err();
        assert!(matches!(err, WalletError::EncryptionError(_)));
    }

    #[test]
    fn validate_wallet_secret_inputs_accepts_valid() {
        assert!(validate_wallet_secret_inputs("0xdeadbeef", "ValidPass123!xY9").is_ok());
    }

    #[test]
    fn format_wallet_private_key_preserves_known_prefixes() {
        let bare = "abc123";
        assert_eq!(format_wallet_private_key(bare), format!("{}{}", LAZA_KEY_PREFIX, bare));
        let prefixed = format!("{}abc123", LAZA_KEY_PREFIX);
        assert_eq!(format_wallet_private_key(&prefixed), prefixed);
        let pq = format!("{}abc123", LAZAPQC_PREFIX);
        assert_eq!(format_wallet_private_key(&pq), pq);
        let hybrid = format!("{}abc123", LAZAHYBRID_PREFIX);
        assert_eq!(format_wallet_private_key(&hybrid), hybrid);
    }
}
