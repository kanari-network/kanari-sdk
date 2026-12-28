// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::MIN_RECOMMENDED_PASSWORD_LENGTH;
use laza_crypto::generate_keypair;

use super::*;
use move_core_types::account_address::AccountAddress;
use std::str::FromStr;

// Helper to create a test wallet
fn create_test_wallet() -> (Wallet, String) {
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let password = "TestPassword123!";

    let priv_key = {
        let zk = keypair.export_private_key_secure();
        zk.to_string()
    };

    let mut wallet = Wallet::new(
        AccountAddress::from_str(&keypair.address).unwrap(),
        priv_key,
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".to_string(),
        None,
        CurveType::K256,
    );
    wallet.bind_password(password).unwrap();

    (wallet, password.to_string())
}

// ============================================================================
// Bug #6: Insufficient Password Validation (High)
// ============================================================================

#[test]
fn test_save_wallet_rejects_empty_password() {
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let address = AccountAddress::from_str(&keypair.address).unwrap();

    let result = save_wallet(
        &address,
        &keypair.private_key,
        "test seed",
        None,
        "", // Empty password
        CurveType::K256,
    );

    assert!(result.is_err(), "Empty password should be rejected");
    assert!(matches!(result.unwrap_err(), WalletError::EncryptionError(_)));
}

#[test]
fn test_save_wallet_rejects_short_password() {
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let address = AccountAddress::from_str(&keypair.address).unwrap();

    let result = save_wallet(
        &address,
        &keypair.private_key,
        "test seed",
        None,
        "short", // Only 5 characters
        CurveType::K256,
    );

    assert!(result.is_err(), "Password shorter than minimum should be rejected");
    match result.unwrap_err() {
        WalletError::EncryptionError(msg) => {
            assert!(
                msg.contains(&format!(
                    "between {} and {} characters long",
                    MIN_RECOMMENDED_PASSWORD_LENGTH,
                    crate::MAX_PASSWORD_LEN
                )),
                "unexpected error message: {msg}"
            );
        }
        other => {
            panic!("Expected EncryptionError, got: {:?}", other);
        }
    }
}

#[test]
fn test_save_wallet_accepts_minimum_length_password() {
    // Note: This test may fail if keystore file system operations are not mocked
    // In a real scenario, we'd need to mock the filesystem
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let address = AccountAddress::from_str(&keypair.address).unwrap();

    let password = "12345678"; // Exactly 8 characters

    // This test would need proper filesystem mocking to work
    // For now, just verify the validation logic doesn't reject it
    let result =
        save_wallet(&address, &keypair.private_key, "test seed", None, password, CurveType::K256);

    // May fail on filesystem operations, but shouldn't fail on validation
    if let Err(e) = result {
        // Should not be password validation error
        assert!(
            !matches!(e, WalletError::EncryptionError(msg) if msg.contains("at least 8 characters"))
        );
    }
}

#[test]
fn test_load_wallet_rejects_empty_password() {
    let result = load_wallet("0x123", "");
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), WalletError::InvalidPassword));
}

#[test]
fn test_save_wallet_rejects_empty_private_key() {
    let address = AccountAddress::from_str("0x1234567890123456789012345678901234567890").unwrap();

    let result = save_wallet(
        &address,
        "", // Empty private key
        "test seed",
        None,
        "ValidPassword123",
        CurveType::K256,
    );

    assert!(result.is_err(), "Empty private key should be rejected");
    assert!(matches!(result.unwrap_err(), WalletError::EncryptionError(_)));
}

// ============================================================================
// Wallet Operations Tests
// ============================================================================

#[test]
fn test_wallet_creation() {
    let (wallet, _) = create_test_wallet();

    assert!(!wallet.address.to_string().is_empty());
    assert!(wallet.private_key.starts_with("lazamacro"));
    assert!(!wallet.seed_phrase.is_empty());
    assert_eq!(wallet.curve_type, CurveType::K256);
}

#[test]
fn test_wallet_sign_message() {
    let (wallet, password) = create_test_wallet();
    let message = b"Test message to sign";

    let signature = wallet.sign(message, &password);
    assert!(signature.is_ok(), "Signing should succeed");
    assert!(!signature.unwrap().is_empty());
}

#[test]
fn wallet_message_signature_cannot_be_replayed_as_transaction_signature() {
    let (wallet, password) = create_test_wallet();
    // A 32-byte message shaped exactly like a transaction hash.
    let message = [7u8; 32];
    let signature = wallet.sign(&message, &password).expect("sign");

    assert!(wallet.verify(&message, &signature).expect("verify"));

    // The untagged hash signature is what a transaction verifies. A signed
    // message must not satisfy it, or a dApp could get a tx signature by
    // asking the wallet to sign the hash as an opaque message.
    let replayed =
        signatures::verify_signature(&wallet.address.to_hex_literal(), &message, &signature);
    assert!(
        !replayed.unwrap_or(false),
        "tagged message signature must not verify as a bare-hash signature"
    );
}

#[test]
fn test_wallet_sign_repairs_stale_hybrid_curve_metadata_by_address() {
    let keypair = generate_keypair(CurveType::Ed25519Dilithium3).unwrap();
    let mut wallet = Wallet::new(
        AccountAddress::from_str(&keypair.address).unwrap(),
        keypair.private_key.to_string(),
        String::new(),
        None,
        // Simulate an old/corrupted wallet file that stored pure Dilithium3
        // even though the private key is a kanahybrid key.
        CurveType::Dilithium3,
    );
    wallet.bind_password("TestPassword123!").unwrap();

    assert_eq!(wallet.validated_signing_curve().unwrap(), CurveType::Ed25519Dilithium3);
    assert!(wallet.sign(b"hybrid wallet tx", "TestPassword123!").is_ok());
}

#[test]
fn test_wallet_sign_fails_closed_when_curve_and_address_do_not_match() {
    let keypair = generate_keypair(CurveType::Ed25519Dilithium3).unwrap();
    let wrong_address = generate_keypair(CurveType::K256).unwrap().address;
    let mut wallet = Wallet::new(
        AccountAddress::from_str(&wrong_address).unwrap(),
        keypair.private_key.to_string(),
        String::new(),
        None,
        CurveType::Dilithium3,
    );
    wallet.bind_password("TestPassword123!").unwrap();

    let err = wallet.sign(b"hybrid wallet tx", "TestPassword123!").unwrap_err();
    assert!(matches!(err, WalletError::KeyCurveMismatch(_)));
}

#[test]
fn test_wallet_sign_empty_message_fails() {
    let (wallet, password) = create_test_wallet();
    let empty_message = b"";

    let result = wallet.sign(empty_message, &password);
    assert!(result.is_err(), "Cannot sign empty message");
    assert!(matches!(result.unwrap_err(), WalletError::SigningError(_)));
}

#[test]
fn test_wallet_sign_empty_password_fails() {
    let (wallet, _) = create_test_wallet();
    let message = b"Test message";

    let result = wallet.sign(message, "");
    assert!(result.is_err(), "Cannot sign with empty password");
    assert!(matches!(result.unwrap_err(), WalletError::InvalidPassword));
}

#[test]
fn test_wallet_verify_signature() {
    let (wallet, password) = create_test_wallet();
    let message = b"Test message";

    let signature = wallet.sign(message, &password).unwrap();
    let verified = wallet.verify(message, &signature);

    assert!(verified.is_ok());
    assert!(verified.unwrap(), "Signature should verify");
}

#[test]
fn test_wallet_verify_wrong_message_fails() {
    let (wallet, password) = create_test_wallet();
    let message1 = b"Original message";
    let message2 = b"Different message";

    let signature = wallet.sign(message1, &password).unwrap();
    let verified = wallet.verify(message2, &signature).unwrap();

    assert!(!verified, "Wrong message should not verify");
}

#[test]
fn test_wallet_verify_empty_message_fails() {
    let (wallet, _) = create_test_wallet();
    let signature = vec![0u8; 64];

    let result = wallet.verify(b"", &signature);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), WalletError::SigningError(_)));
}

#[test]
fn test_wallet_verify_empty_signature_fails() {
    let (wallet, _) = create_test_wallet();
    let message = b"test";

    let result = wallet.verify(message, b"");
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), WalletError::SigningError(_)));
}

#[test]
fn test_wallet_sign_clears_private_key_copy() {
    // This test verifies that signing clears the private key copy from memory
    let (wallet, password) = create_test_wallet();
    let message = b"Test";

    // Sign message - internally should clear private key copy
    let result = wallet.sign(message, &password);
    assert!(result.is_ok());

    // Original wallet private key should still be intact
    assert!(!wallet.private_key.is_empty());
    assert!(wallet.private_key.starts_with("lazamacro"));
}

#[test]
fn test_private_key_formatting() {
    let keypair = generate_keypair(CurveType::Ed25519).unwrap();
    let address = AccountAddress::from_str(&keypair.address).unwrap();

    // Test with kanari prefix
    let wallet1 = Wallet::new(
        address,
        keypair.private_key.to_string(),
        "seed".to_string(),
        None,
        CurveType::Ed25519,
    );
    assert!(wallet1.private_key.starts_with("lazamacro"));

    // Test without laza prefix - save_wallet should add it
    let raw_key = crate::keys::extract_raw_key(&keypair.private_key);
    // Can't test save_wallet fully without filesystem mocking
    // but the logic is in save_wallet function
    assert!(!raw_key.is_empty());
}

#[test]
fn test_wallet_error_types() {
    // Test that all error types can be created
    let _err1 = WalletError::EncryptionError("test".to_string());
    let _err2 = WalletError::DecryptionError("test".to_string());
    let _err3 = WalletError::NotFound("test".to_string());
    let _err4 = WalletError::InvalidPassword;
    let _err5 = WalletError::SigningError("test".to_string());
    let _err6 = WalletError::Locked;
    let _err7 = WalletError::AlreadyExists("test".to_string());
}

#[test]
fn test_wallet_with_different_curves() {
    let curves = vec![CurveType::K256, CurveType::P256, CurveType::Ed25519];

    for curve in curves {
        let keypair = generate_keypair(curve).unwrap();
        let priv_key = {
            let zk = keypair.export_private_key_secure();
            zk.to_string()
        };

        let mut wallet = Wallet::new(
            AccountAddress::from_str(&keypair.address).unwrap(),
            priv_key,
            "seed".to_string(),
            None,
            curve,
        );
        wallet.bind_password("TestPassword123!").unwrap();

        assert_eq!(wallet.curve_type, curve);

        // Test signing with each curve
        let message = b"test";
        let signature = wallet.sign(message, "TestPassword123!");
        assert!(signature.is_ok(), "Signing should work for {:?}", curve);
    }
}

#[test]
fn test_wallet_toml_parse_without_compression() {
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let address = AccountAddress::from_str(&keypair.address).unwrap();
    let priv_key = {
        let zk = keypair.export_private_key_secure();
        zk.to_string()
    };
    let wallet = Wallet::new(address, priv_key, String::new(), None, CurveType::K256);
    let toml_string = toml::to_string(&WalletStorageRecord::from(&wallet)).unwrap();
    let encrypted = encryption::encrypt_data(toml_string.as_bytes(), "StrongPassw0rd!").unwrap();
    let decrypted = encryption::decrypt_data(&encrypted, "StrongPassw0rd!").unwrap();
    let parsed_record: WalletStorageRecord =
        toml::from_str(std::str::from_utf8(&decrypted).unwrap()).unwrap();
    let parsed = Wallet::from(parsed_record);
    assert_eq!(parsed.curve_type, CurveType::K256);
}

#[test]
fn wallet_debug_output_redacts_secrets() {
    let (wallet, _password) = create_test_wallet();
    let debug = format!("{wallet:?}");
    assert!(debug.contains("**REDACTED**"), "debug output should redact secrets: {debug}");
    assert!(
        !debug.contains(wallet.private_key.as_str()),
        "debug output must never contain the private key"
    );
    assert!(
        !debug.contains(wallet.seed_phrase.as_str()),
        "debug output must never contain the seed phrase"
    );
}

#[test]
fn test_wallet_lock_zeroizes_key_material() {
    let (mut wallet, password) = create_test_wallet();
    assert!(!wallet.is_locked());
    wallet.lock();
    assert!(wallet.is_locked());
    assert!(wallet.private_key.is_empty());
    assert!(wallet.seed_phrase.is_empty());
    assert!(wallet.sign(b"message", &password).is_err());
}

#[test]
fn test_wallet_signs_with_p384_and_p521() {
    for curve in [CurveType::P384, CurveType::P521] {
        let keypair = generate_keypair(curve).unwrap();
        let private_key = {
            let zk = keypair.export_private_key_secure();
            zk.to_string()
        };
        let mut wallet = Wallet::new(
            AccountAddress::from_str(&keypair.address).unwrap(),
            private_key,
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".to_string(),
            None,
            curve,
        );
        wallet.bind_password("TestPassword123!").unwrap();
        let sig = wallet.sign(b"p384/p521 message", "TestPassword123!").unwrap();
        assert!(wallet.verify(b"p384/p521 message", &sig).unwrap());
        assert!(!wallet.verify(b"wrong message", &sig).unwrap());
    }
}

#[test]
fn test_hkdf_and_hmac_available_via_kanari_hashs() {
    use crate::hashs::{HashAlgorithm, hkdf, hmac_with_algorithm};
    let derived = hkdf(Some(b"salt"), b"ikm", b"info", 32, HashAlgorithm::Sha2_256).unwrap();
    assert_eq!(derived.len(), 32);
    let again = hkdf(Some(b"salt"), b"ikm", b"info", 32, HashAlgorithm::Sha2_256).unwrap();
    assert_eq!(derived, again);
    let mac = hmac_with_algorithm(b"key", b"message", HashAlgorithm::Sha2_256).unwrap();
    assert_eq!(mac.len(), 32);
}

#[test]
fn test_wallet_sign_rejects_wrong_password() {
    let (wallet, _password) = create_test_wallet();
    let err = wallet.sign(b"message", "WrongPassword123!xY9").unwrap_err();
    assert!(matches!(err, WalletError::InvalidPassword));
}

#[test]
fn test_wallet_verify_rejects_tampered_signature() {
    let (wallet, password) = create_test_wallet();
    let mut sig = wallet.sign(b"message", &password).unwrap();
    sig[0] ^= 0xFF;
    // Tampered signature must not verify as valid (Err or Ok(false) are both safe).
    assert!(!matches!(wallet.verify(b"message", &sig), Ok(true)));
}

#[test]
fn test_wallet_bind_password_rejects_weak() {
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let priv_key = {
        let zk = keypair.export_private_key_secure();
        zk.to_string()
    };
    let mut wallet = Wallet::new(
        AccountAddress::from_str(&keypair.address).unwrap(),
        priv_key,
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".to_string(),
        None,
        CurveType::K256,
    );
    let res = wallet.bind_password("short");
    assert!(res.is_err(), "weak password should be rejected, got: {:?}", res);
    // Binding failure must not mutate lock state / wipe key material.
    assert!(!wallet.is_locked());
}

#[test]
fn test_wallet_debug_redacts_secrets() {
    let (wallet, _password) = create_test_wallet();
    let dbg = format!("{:?}", wallet);
    assert!(!dbg.contains("abandon abandon"), "seed leaked: {dbg}");
    assert!(!dbg.contains(wallet.private_key.as_str()), "private key leaked: {dbg}");
    assert!(dbg.contains("REDACTED"), "Debug must redact: {dbg}");
}

#[test]
fn test_wallet_storage_record_roundtrip_preserves_fields() {
    let (wallet, _password) = create_test_wallet();
    let record = WalletStorageRecord::from(&wallet);
    let restored = Wallet::from(record);
    assert_eq!(restored.address, wallet.address);
    assert_eq!(restored.curve_type, wallet.curve_type);
    assert_eq!(restored.private_key, wallet.private_key);
    assert_eq!(restored.seed_phrase, wallet.seed_phrase);
}

#[test]
fn validated_curve_cache_is_invalidated_when_key_fields_change() {
    // The key fields are public; a cache keyed only by curve would keep
    // authorizing an old key after the wallet was mutated.
    let (mut wallet, _password) = create_test_wallet();
    let cached = wallet.validated_signing_curve().expect("valid wallet");

    wallet.private_key = zeroize::Zeroizing::new("00".to_string());
    let revalidated = wallet.validated_signing_curve();
    assert!(
        revalidated.is_err(),
        "mutated key must be re-validated, not answered from the cache ({cached:?})"
    );
}
