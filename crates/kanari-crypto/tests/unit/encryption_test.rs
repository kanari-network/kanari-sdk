// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use base64::engine::general_purpose;
use std::io;

// ============================================================================
// Bug #3: Memory Safety in secure_clear/secure_erase (Critical)
// ============================================================================

#[test]
fn test_secure_erase_clears_memory() {
    let mut data = vec![0xAA; 100]; // Fill with pattern

    // Verify data is set
    assert!(data.iter().all(|&b| b == 0xAA), "Data should be initialized");

    // Secure erase
    secure_erase(&mut data);

    // Verify data is zeroed
    assert!(data.iter().all(|&b| b == 0), "Data should be zeroed after secure_erase");
}

#[test]
fn test_secure_erase_empty_array() {
    let mut data = vec![];
    secure_erase(&mut data); // Should not panic
    assert_eq!(data.len(), 0);
}

#[test]
fn test_secure_erase_large_data() {
    let mut data = vec![0xFF; 10_000];
    secure_erase(&mut data);
    assert!(data.iter().all(|&b| b == 0), "Large data should be fully zeroed");
}

// ============================================================================
// Bug #5: Weak Argon2 Parameters (High)
// ============================================================================

#[test]
fn test_argon2_parameters_meet_owasp_standards() {
    let params = laza_crypto::hashs::argon2::argon2_params_for_version(ENCRYPTION_FORMAT_VERSION)
        .expect("Should create valid Argon2 params");
    assert!(params.m_cost() >= 46000, "Memory cost too low: {} KB", params.m_cost());
    assert!(params.t_cost() >= 2, "Time cost too low: {}", params.t_cost());
    assert_eq!(params.p_cost(), 4, "Parallelism should match configured production params");
}

#[test]
fn test_legacy_argon2_version_rejected() {
    assert!(laza_crypto::hashs::argon2::argon2_params_for_version(1).is_err());
    let legacy = EncryptedData {
        ciphertext: general_purpose::STANDARD.encode(b"x"),
        nonce: general_purpose::STANDARD.encode([0u8; 12]),
        salt: general_purpose::STANDARD.encode([0u8; 16]),
        version: 1,
    };
    assert!(decrypt_data(&legacy, "pw").is_err());
}

// ============================================================================
// Bug #6: Legacy Insecure Format (Critical)
// ============================================================================

#[test]
fn test_new_encryption_uses_secure_format() {
    let data = b"test data";
    let password = "password123";

    let encrypted = encrypt_data(data, password).expect("Encryption should succeed");

    assert!(!encrypted.ciphertext.is_empty(), "Should use base64 ciphertext");
    assert!(!encrypted.nonce.is_empty(), "Should use base64 nonce");
    assert!(!encrypted.salt.is_empty(), "Should store salt");
    assert_eq!(encrypted.version, ENCRYPTION_FORMAT_VERSION);

    let decrypted = decrypt_data(&encrypted, password).expect("Decryption should succeed");
    assert_eq!(decrypted, data);
}

#[test]
fn test_new_encryption_uses_unique_salt() {
    let data = b"test data";
    let password = "password123";

    let encrypted1 = encrypt_data(data, password).unwrap();
    let encrypted2 = encrypt_data(data, password).unwrap();

    assert_ne!(encrypted1.salt, encrypted2.salt, "Each encryption should use unique salt");
    assert_ne!(encrypted1.nonce, encrypted2.nonce, "Each encryption should use unique nonce");

    let decrypted1 = decrypt_data(&encrypted1, password).unwrap();
    let decrypted2 = decrypt_data(&encrypted2, password).unwrap();
    assert_eq!(decrypted1, data);
    assert_eq!(decrypted2, data);
}

#[test]
fn test_old_format_decryption() {
    let data = b"legacy data";
    let password = "password123";

    let encrypted = encrypt_data(data, password).expect("Encryption should succeed");
    let decrypted = decrypt_data(&encrypted, password).expect("Should decrypt current format");
    assert_eq!(decrypted, data, "Decrypted data should match original");
}

#[test]
fn test_encrypt_decrypt_roundtrip() {
    let original = b"Hello, World! This is a test message.";
    let password = "secure_password_123!";

    let encrypted = encrypt_data(original, password).expect("Encryption failed");
    let decrypted = decrypt_data(&encrypted, password).expect("Decryption failed");

    assert_eq!(decrypted.as_slice(), original, "Roundtrip should preserve data");
}

#[test]
fn test_encrypt_string_decrypt_string() {
    let original = "Hello, World! ??? ??? ??";
    let password = "strong_password!@#";

    let encrypted = encrypt_string(original, password).expect("String encryption failed");
    let decrypted = decrypt_string(&encrypted, password).expect("String decryption failed");

    assert_eq!(decrypted, original, "Decrypted string should match");
}

#[test]
fn test_decrypt_with_wrong_password_fails() {
    let data = b"secret";
    let correct_password = "password123";
    let wrong_password = "wrong_password";

    let encrypted = encrypt_data(data, correct_password).unwrap();
    let result = decrypt_data(&encrypted, wrong_password);

    assert!(result.is_err(), "Decryption with wrong password should fail");
    assert!(matches!(result.unwrap_err(), EncryptionError::DecryptionError));
}

#[test]
fn test_encrypt_empty_data() {
    let data = b"";
    let password = "password";

    let encrypted = encrypt_data(data, password).expect("Should encrypt empty data");
    let decrypted = decrypt_data(&encrypted, password).expect("Should decrypt empty data");

    assert_eq!(decrypted, data, "Empty data roundtrip should work");
}

#[test]
fn test_encrypt_large_data() {
    let data = vec![0x42; 1_000_000]; // 1 MB
    let password = "password";

    let encrypted = encrypt_data(&data, password).expect("Should encrypt large data");
    let decrypted = decrypt_data(&encrypted, password).expect("Should decrypt large data");

    assert_eq!(decrypted, data, "Large data roundtrip should work");
}

#[test]
fn test_stream_encrypt_decrypt_roundtrip() {
    let data = b"streaming secret payload that spans chunks".repeat(16);
    let password = "stream_password";
    let mut encrypted = Vec::new();

    let header = encrypt_stream(data.as_slice(), &mut encrypted, password, 32).unwrap();
    let mut decrypted = Vec::new();
    decrypt_stream(&header, encrypted.as_slice(), &mut decrypted, password).unwrap();

    assert_eq!(decrypted, data);
}

#[test]
fn test_stream_decrypt_rejects_corruption() {
    let data = b"streaming secret";
    let password = "stream_password";
    let mut encrypted = Vec::new();
    let header = encrypt_stream(data.as_slice(), &mut encrypted, password, 8).unwrap();
    encrypted[10] ^= 0x01;

    let result = decrypt_stream(&header, encrypted.as_slice(), Vec::new(), password);
    assert!(result.is_err());
}

#[test]
fn test_stream_decrypt_rejects_truncation() {
    let data = b"streaming secret";
    let password = "stream_password";
    let mut encrypted = Vec::new();
    let header = encrypt_stream(data.as_slice(), &mut encrypted, password, 8).unwrap();
    encrypted.truncate(encrypted.len().saturating_sub(2));

    let result = decrypt_stream(&header, encrypted.as_slice(), Vec::new(), password);
    assert!(result.is_err());
}

#[test]
fn test_stream_decrypt_rejects_oversized_chunk_header() {
    let password = "stream_password";
    let mut header = encrypt_stream(b"data".as_slice(), &mut Vec::new(), password, 8).unwrap();
    header.chunk_size = (super::stream::MAX_STREAM_CHUNK_SIZE as u32) + 1;
    let result = StreamDecryptingReader::new(&header, io::empty(), password);
    assert!(matches!(result, Err(EncryptionError::InvalidInput(_))));
}

#[test]
fn test_stream_decrypt_rejects_wrong_password() {
    let data = b"streaming secret";
    let mut encrypted = Vec::new();
    let header = encrypt_stream(data.as_slice(), &mut encrypted, "correct-password", 8).unwrap();
    let mut out = Vec::new();
    let result = decrypt_stream(&header, encrypted.as_slice(), &mut out, "wrong-password");
    assert!(result.is_err(), "wrong password must not decrypt stream");
}

#[test]
fn test_stream_decrypt_rejects_invalid_header_fields() {
    let password = "stream_password";
    let mut encrypted = Vec::new();
    let mut header = encrypt_stream(b"data".as_slice(), &mut encrypted, password, 8).unwrap();

    let mut bad = header.clone();
    bad.format_version = 999;
    assert!(decrypt_stream(&bad, encrypted.as_slice(), Vec::new(), password).is_err());

    let mut bad = header.clone();
    bad.algorithm = "BAD".to_string();
    assert!(decrypt_stream(&bad, encrypted.as_slice(), Vec::new(), password).is_err());

    let mut bad = header.clone();
    bad.nonce = "not-base64!!!".to_string();
    assert!(decrypt_stream(&bad, encrypted.as_slice(), Vec::new(), password).is_err());

    let mut bad = header.clone();
    bad.nonce = general_purpose::STANDARD.encode([0u8; 3]); // wrong length
    assert!(decrypt_stream(&bad, encrypted.as_slice(), Vec::new(), password).is_err());

    // zero chunk size also invalid
    header.chunk_size = 0;
    assert!(decrypt_stream(&header, encrypted.as_slice(), Vec::new(), password).is_err());
}

#[test]
fn test_stream_encrypt_rejects_zero_chunk_size() {
    let mut out = Vec::new();
    let err = encrypt_stream(b"data".as_slice(), &mut out, "pw", 0).unwrap_err();
    assert!(matches!(err, EncryptionError::InvalidInput(_)));
}

#[test]
fn test_different_passwords_produce_different_ciphertexts() {
    let data = b"same data";
    let password1 = "password1";
    let password2 = "password2";

    let encrypted1 = encrypt_data(data, password1).unwrap();
    let encrypted2 = encrypt_data(data, password2).unwrap();

    assert_ne!(encrypted1.ciphertext, encrypted2.ciphertext);
}

#[test]
fn test_same_password_produces_different_ciphertexts() {
    let data = b"same data";
    let password = "password";
    let encrypted1 = encrypt_data(data, password).unwrap();
    let encrypted2 = encrypt_data(data, password).unwrap();
    assert_ne!(encrypted1.salt, encrypted2.salt);
    assert_ne!(encrypted1.nonce, encrypted2.nonce);
}

#[test]
fn test_encrypted_data_get_methods() {
    let data = b"test";
    let password = "password";
    let encrypted = encrypt_data(data, password).unwrap();
    let ciphertext = encrypted.get_ciphertext().expect("Should get ciphertext");
    assert!(!ciphertext.is_empty());
    let nonce = encrypted.get_nonce().expect("Should get nonce");
    assert_eq!(nonce.len(), 12, "Nonce should be 12 bytes for AES-GCM");
}

#[test]
fn test_invalid_nonce_length() {
    let encrypted = EncryptedData {
        ciphertext: general_purpose::STANDARD.encode(b"data"),
        nonce: general_purpose::STANDARD.encode(b"short"),
        salt: general_purpose::STANDARD.encode([7u8; 16]),
        version: ENCRYPTION_FORMAT_VERSION,
    };
    assert!(decrypt_data(&encrypted, "password").is_err());
}

#[test]
fn test_legacy_array_format_is_rejected() {
    let legacy = serde_json::json!({
        "ciphertext": "",
        "ciphertext_array": [1, 2, 3, 4],
        "nonce": "",
        "nonce_array": [5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        "salt": "c2FsdA==",
        "version": 2
    });
    let data: EncryptedData = serde_json::from_value(legacy).expect("shape deserializes");
    let err = decrypt_data(&data, "password").unwrap_err();
    assert!(matches!(err, EncryptionError::InvalidFormat(_)));
}

#[test]
fn test_invalid_base64_fields_rejected() {
    let bad = EncryptedData {
        ciphertext: "!!!not base64!!!".to_string(),
        nonce: general_purpose::STANDARD.encode([1u8; 12]),
        salt: general_purpose::STANDARD.encode([2u8; 16]),
        version: ENCRYPTION_FORMAT_VERSION,
    };
    assert!(decrypt_data(&bad, "password").is_err());
}

#[test]
fn test_encryption_scheme_properties() {
    assert!(!EncryptionScheme::Aes256Gcm.is_quantum_resistant());
    assert_eq!(EncryptionScheme::Aes256Gcm.security_level(), 4);
}

#[test]
fn test_encrypted_data_display() {
    let data = b"test";
    let password = "password";
    let encrypted = encrypt_data(data, password).unwrap();
    let display = format!("{}", encrypted);
    assert!(display.contains("EncryptedData"));
    assert!(display.contains("ciphertext"));
}

#[test]
fn test_encrypted_data_debug_does_not_leak_secrets() {
    let encrypted = encrypt_data(b"TOPSECRET", "password123").unwrap();
    let dbg = format!("{:?}", encrypted);
    assert!(!dbg.contains(&encrypted.ciphertext), "Debug leaked ciphertext: {dbg}");
    assert!(!dbg.contains(&encrypted.nonce), "Debug leaked nonce: {dbg}");
    assert!(!dbg.contains(&encrypted.salt), "Debug leaked salt: {dbg}");
    assert!(dbg.contains("REDACTED"), "Debug must redact: {dbg}");
}

#[test]
fn test_stream_header_debug_does_not_leak_secrets() {
    let mut out = Vec::new();
    let header = encrypt_stream(b"data".as_slice(), &mut out, "password123", 8).unwrap();
    let dbg = format!("{:?}", header);
    assert!(!dbg.contains(&header.salt), "Debug leaked salt: {dbg}");
    assert!(!dbg.contains(&header.nonce), "Debug leaked nonce: {dbg}");
    assert!(dbg.contains("REDACTED"), "Debug must redact: {dbg}");
}

fn tamper_first_b64_char(value: &mut serde_json::Value, field: &str) {
    let original = value[field].as_str().expect("field is a string").to_string();
    let mut chars: Vec<char> = original.chars().collect();
    assert!(!chars.is_empty(), "field {field} must not be empty to tamper");
    chars[0] = if chars[0] == 'A' { 'B' } else { 'A' };
    value[field] = serde_json::json!(chars.into_iter().collect::<String>());
}

#[test]
fn test_decrypt_rejects_tampered_ciphertext() {
    let password = "StrongPassw0rd!xY9";
    let encrypted = encrypt_data(b"secret payload", password).unwrap();
    let mut value = serde_json::to_value(&encrypted).unwrap();
    tamper_first_b64_char(&mut value, "ciphertext");
    let tampered: EncryptedData = serde_json::from_value(value).unwrap();
    assert!(decrypt_data(&tampered, password).is_err());
}

#[test]
fn test_decrypt_rejects_tampered_nonce() {
    let password = "StrongPassw0rd!xY9";
    let encrypted = encrypt_data(b"secret payload", password).unwrap();
    let mut value = serde_json::to_value(&encrypted).unwrap();
    tamper_first_b64_char(&mut value, "nonce");
    let tampered: EncryptedData = serde_json::from_value(value).unwrap();
    assert!(decrypt_data(&tampered, password).is_err());
}

#[test]
fn test_decrypt_rejects_tampered_salt() {
    let password = "StrongPassw0rd!xY9";
    let encrypted = encrypt_data(b"secret payload", password).unwrap();
    let mut value = serde_json::to_value(&encrypted).unwrap();
    tamper_first_b64_char(&mut value, "salt");
    let tampered: EncryptedData = serde_json::from_value(value).unwrap();
    assert!(decrypt_data(&tampered, password).is_err());
}

#[test]
fn test_decrypt_rejects_unknown_version() {
    let password = "StrongPassw0rd!xY9";
    let encrypted = encrypt_data(b"secret payload", password).unwrap();
    let mut value = serde_json::to_value(&encrypted).unwrap();
    value["version"] = serde_json::json!(999);
    let tampered: EncryptedData = serde_json::from_value(value).unwrap();
    assert!(decrypt_data(&tampered, password).is_err());
}
