// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Property-based fuzzing tests for kanari-crypto using proptest
//! These tests generate random inputs to find edge cases and bugs

use kanari_crypto::{decrypt_data, encrypt_data, is_password_strong};
use laza_crypto::{
    CurveType, generate_keypair, hash_data, keypair_from_mnemonic, keypair_from_seed,
    signatures::{sign_message, verify_signature},
};
use proptest::prelude::*;

const DEFAULT_CRYPTO_FUZZ_CASES: u32 = 32;

fn crypto_fuzz_config() -> proptest::test_runner::Config {
    let mut config = proptest::test_runner::Config {
        cases: std::env::var("KANARI_CRYPTO_PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_CRYPTO_FUZZ_CASES),
        ..proptest::test_runner::Config::default()
    };
    // Avoid "Too many global rejects" when using prop_assume with random data
    config.max_global_rejects = 10000;
    config
}

/// Fuzz test signature verification with random data
#[test]
fn prop_fuzz_signature_verification() {
    proptest!(crypto_fuzz_config(), |(curve_byte in 0u8..3u8, message: Vec<u8>)| {
        // Limit message size to avoid timeout
        prop_assume!(message.len() <= 1024);

        let curve_type = match curve_byte {
            0 => CurveType::K256,
            1 => CurveType::P256,
            2 => CurveType::Ed25519,
            _ => return Ok(()),
        };

        // Generate keypair - should not panic
        let Ok(keypair) = generate_keypair(curve_type) else {
            return Ok(());
        };

        // Sign message - should not panic
        let Ok(signature) = sign_message(&keypair.private_key, &message, curve_type) else {
            return Ok(());
        };

        // Verify with tagged address - should succeed
        let tagged_addr = keypair.tagged_address();
        let verify_result = verify_signature(&tagged_addr, &message, &signature);

        prop_assert!(verify_result.is_ok(), "Verification should not error");
        prop_assert!(verify_result.unwrap(), "Valid signature should verify successfully");

        // Test corrupted signature - should fail or return false
        if !signature.is_empty() {
            let mut corrupted_sig = signature.clone();
            corrupted_sig[0] = corrupted_sig[0].wrapping_add(1);

            if let Ok(result) = verify_signature(&tagged_addr, &message, &corrupted_sig) {
                prop_assert!(!result, "Corrupted signature should fail");
            }
        }

        // Test wrong message - should fail or return false
        if !message.is_empty() {
            let mut wrong_msg = message.clone();
            wrong_msg[0] = wrong_msg[0].wrapping_add(1);

            if let Ok(result) = verify_signature(&tagged_addr, &wrong_msg, &signature) {
                prop_assert!(!result, "Signature should not verify for different message");
            }
        }
    });
}

/// Fuzz test encryption/decryption roundtrip
#[test]
fn prop_fuzz_encryption_roundtrip() {
    proptest!(crypto_fuzz_config(), |(password_bytes in proptest::collection::vec(any::<u8>(), 8..64), plaintext in proptest::collection::vec(any::<u8>(), 0..1024))| {
        // Convert password to string (skip invalid UTF-8)
        let Ok(password) = std::str::from_utf8(&password_bytes) else {
            return Ok(());
        };

        // Skip empty passwords (rare with 8..64, but handle)
        if password.is_empty() {
            return Ok(());
        }

        // Encrypt - should not panic
        let Ok(encrypted) = encrypt_data(&plaintext, password) else {
            return Ok(());
        };

        // Decrypt with correct password - should succeed
        let decrypted = decrypt_data(&encrypted, password);
        prop_assert!(decrypted.is_ok(), "Decryption with correct password should succeed");
        prop_assert_eq!(decrypted.unwrap(), plaintext, "Decrypted data should match original");

        // Decrypt with wrong password - should fail
        let wrong_password = format!("{}_wrong", password);
        let wrong_result = decrypt_data(&encrypted, &wrong_password);
        prop_assert!(wrong_result.is_err(), "Wrong password should fail decryption");
    });
}

/// Fuzz test hashing functions
#[test]
fn prop_fuzz_hash_functions() {
    proptest!(crypto_fuzz_config(), |(data: Vec<u8>)| {
        // Limit data size
        prop_assume!(data.len() <= 1024);

        // Hash multiple times - should be deterministic
        let hash1 = hash_data(&data);
        let hash2 = hash_data(&data);
        prop_assert_eq!(hash1.clone(), hash2, "Hashing same data should produce same result");

        // Hash length should be consistent
        prop_assert_eq!(hash1.len(), 32, "SHA3-256 should produce 32-byte hash");

        // Empty data should still hash
        let empty_hash = hash_data(&[]);
        prop_assert_eq!(empty_hash.len(), 32, "Empty data hash should be 32 bytes");

        // Different data should produce different hashes (most of the time)
        if !data.is_empty() {
            let mut modified = data.clone();
            modified[0] = modified[0].wrapping_add(1);
            let modified_hash = hash_data(&modified);

            // Very small chance of collision, but extremely unlikely
            prop_assert_ne!(hash1, modified_hash, "Different data should produce different hashes");
        }
    });
}

/// Fuzz test password validation
#[test]
fn prop_fuzz_password_validation() {
    proptest!(crypto_fuzz_config(), |(password_bytes: Vec<u8>)| {
        // Limit size
        prop_assume!(password_bytes.len() <= 128);

        // Convert to string
        let Ok(password) = std::str::from_utf8(&password_bytes) else {
            return Ok(());
        };

        let is_strong = is_password_strong(password);

        // Check consistency rules
        if password.len() < 16 {
            prop_assert!(!is_strong, "Passwords shorter than 16 chars should be weak");
        }

        if password.chars().any(|c| c.is_control()) {
            prop_assert!(!is_strong, "Passwords with control characters should be weak");
        }

        // If marked as strong, verify it meets complexity requirements
        if is_strong {
            prop_assert!(password.len() >= 16, "Strong password must be at least 16 chars");

            let has_upper = password.chars().any(|c| c.is_uppercase());
            let has_lower = password.chars().any(|c| c.is_lowercase());
            let has_digit = password.chars().any(|c| c.is_numeric());

            const SPECIAL_CHARS: &str = "!@#$%^&*()_+-=[]{}|;:',.<>?/~`\"";
            let has_special = password.chars().any(|c| SPECIAL_CHARS.contains(c));

            prop_assert!(has_upper, "Strong password should have uppercase");
            prop_assert!(has_lower, "Strong password should have lowercase");
            prop_assert!(has_digit || has_special, "Strong password should have digit or special char");
        }
    });
}

/// Fuzz test key generation across all curves
#[test]
fn prop_fuzz_key_generation() {
    proptest!(crypto_fuzz_config(), |(curve_selector: u8)| {
        // Map to different curve types (all 11 supported types)
        let curve_type = match curve_selector % 11 {
            0 => CurveType::K256,
            1 => CurveType::P256,
            2 => CurveType::Ed25519,
            3 => CurveType::Dilithium2,
            4 => CurveType::Dilithium3,
            5 => CurveType::Dilithium5,
            6 => CurveType::SphincsPlusSha256Robust,
            7 => CurveType::FnDsa512,
            8 => CurveType::FnDsa1024,
            9 => CurveType::Ed25519Dilithium3,
            10 => CurveType::K256Dilithium3,
            _ => return Ok(()),
        };

        // Generate keypair - should not panic
        let Ok(keypair) = generate_keypair(curve_type) else {
            return Ok(());
        };

        // Verify basic properties
        prop_assert!(keypair.address.starts_with("0x"), "Address should start with 0x");
        prop_assert!(!keypair.public_key.is_empty(), "Public key should not be empty");

        // Verify tagged address format
        let tagged = keypair.tagged_address();
        prop_assert!(tagged.contains(':'), "Tagged address should contain ':' separator");

        // Parse tagged address back
        if let Some((parsed_curve, parsed_addr)) = laza_crypto::keys::KeyPair::parse_tagged_address(&tagged) {
            prop_assert_eq!(parsed_curve, curve_type, "Parsed curve should match");
            prop_assert!(!parsed_addr.is_empty(), "Parsed address should not be empty");
        } else {
            panic!("Tagged address should always be parseable");
        }
    });
}

/// Fuzz deterministic PQC/hybrid derivation from seeds and mnemonics.
///
/// Covers the new derivation paths: arbitrary 64+ byte seeds must never panic,
/// must be deterministic, and distinct curves must not collide. Arbitrary
/// strings fed as mnemonics must return Ok or Err but never panic.
#[test]
fn prop_fuzz_pqc_mnemonic_derivation() {
    proptest!(crypto_fuzz_config(), |(curve_selector: u8, seed: Vec<u8>)| {
        prop_assume!(seed.len() <= 256);

        let curve_type = match curve_selector % 11 {
            0 => CurveType::K256,
            1 => CurveType::P256,
            2 => CurveType::Ed25519,
            3 => CurveType::Dilithium2,
            4 => CurveType::Dilithium3,
            5 => CurveType::Dilithium5,
            6 => CurveType::SphincsPlusSha256Robust,
            7 => CurveType::FnDsa512,
            8 => CurveType::FnDsa1024,
            9 => CurveType::Ed25519Dilithium3,
            10 => CurveType::K256Dilithium3,
            _ => return Ok(()),
        };

        // Short seeds must be rejected, never panic
        if seed.len() < 64 {
            prop_assert!(keypair_from_seed(&seed, curve_type).is_err());
            return Ok(());
        }

        // Valid-length seeds: derivation succeeds, is deterministic, well-formed
        let kp = keypair_from_seed(&seed, curve_type)
            .expect("64+ byte seed must derive successfully");
        prop_assert!(kp.address.starts_with("0x"));
        prop_assert!(!kp.public_key.is_empty());
        if curve_type.is_post_quantum() {
            prop_assert!(kp.pqc_public_key.is_some());
        }
        let kp2 = keypair_from_seed(&seed, curve_type).expect("repeat derivation");
        prop_assert_eq!(kp.address, kp2.address, "Derivation must be deterministic");
        prop_assert_eq!(kp.public_key, kp2.public_key);
    });

    // Arbitrary strings as mnemonic input: Ok or Err, never a panic.
    proptest!(crypto_fuzz_config(), |(curve_selector: u8, words in proptest::collection::vec("[a-z]{1,8}", 0..30))| {
        let curve_type = match curve_selector % 11 {
            0 => CurveType::K256,
            1 => CurveType::P256,
            2 => CurveType::Ed25519,
            3 => CurveType::Dilithium2,
            4 => CurveType::Dilithium3,
            5 => CurveType::Dilithium5,
            6 => CurveType::SphincsPlusSha256Robust,
            7 => CurveType::FnDsa512,
            8 => CurveType::FnDsa1024,
            9 => CurveType::Ed25519Dilithium3,
            10 => CurveType::K256Dilithium3,
            _ => return Ok(()),
        };
        let phrase = words.join(" ");
        // Must not panic regardless of validity
        if let Ok(kp) = keypair_from_mnemonic(&phrase, curve_type) {
            prop_assert!(kp.address.starts_with("0x"));
            // And a repeat derivation agrees
            let kp2 = keypair_from_mnemonic(&phrase, curve_type).expect("repeat");
            prop_assert_eq!(kp.address, kp2.address);
        }
    });
}

/// Fuzz the zkLogin bundle verifier: arbitrary bytes must never panic.
/// Attackers control `signature` bytes on the mempool path, so serde/ark
/// fallibility here is consensus-critical.
#[test]
fn prop_fuzz_zklogin_bundle_never_panics() {
    use laza_crypto::signatures::zk_authenticator::verify_zklogin_tx_signature;
    proptest!(crypto_fuzz_config(), |(addr: Vec<u8>, msg: Vec<u8>, sig: Vec<u8>)| {
        prop_assume!(addr.len() <= 256 && msg.len() <= 1024 && sig.len() <= 70_000);
        let addr_str = String::from_utf8_lossy(&addr);
        // Ok or Err — never a panic.
        let _ = verify_zklogin_tx_signature(&addr_str, &msg, &sig);
    });
}

/// Fuzz zkLogin claims parsing + standard derivation: no panics, and the
/// determinism/format invariants hold whenever they return Ok.
#[test]
fn prop_fuzz_zklogin_claims_and_address() {
    use laza_crypto::signatures::zklogin::{decode_jwt_claims, derive_zklogin_address_v2};
    proptest!(crypto_fuzz_config(), |(jwt: String, iss: String, aud: String, sub: String)| {
        prop_assume!(jwt.len() <= 4096 && iss.len() <= 128 && aud.len() <= 160 && sub.len() <= 128);
        // Decode: Ok or Err, never panic.
        let _ = decode_jwt_claims(&jwt);
        // Address: 0x + 64 hex and stable whenever it succeeds.
        if let Ok(addr) = derive_zklogin_address_v2(&iss, &aud, &sub, &[1u8; 32]) {
            prop_assert!(addr.starts_with("0x") && addr.len() == 66);
            prop_assert_eq!(
                addr,
                derive_zklogin_address_v2(&iss, &aud, &sub, &[1u8; 32]).unwrap()
            );
        }
    });
}

/// Fuzz malformed `EncryptedData` payloads: attackers control stored
/// ciphertext/nonce/salt fields, so deserialization + decrypt must return
/// Ok/Err but never panic.
#[test]
fn prop_fuzz_encrypted_data_never_panics() {
    use kanari_crypto::EncryptedData;

    proptest!(crypto_fuzz_config(), |(ciphertext: String, nonce: String, salt: String, version: u32)| {
        prop_assume!(ciphertext.len() <= 1024 && nonce.len() <= 256 && salt.len() <= 256);
        let value = serde_json::json!({
            "ciphertext": ciphertext,
            "nonce": nonce,
            "salt": salt,
            "version": version,
        });
        if let Ok(parsed) = serde_json::from_value::<EncryptedData>(value) {
            // Strong password so validation passes and decode/AEAD paths run.
            let _ = decrypt_data(&parsed, "SecurePass123!xY9");
        }
    });
}

/// Arbitrary keystore file bytes must never panic the loader.
#[test]
fn prop_fuzz_keystore_load_never_panics() {
    use kanari_crypto::keystore::Keystore;
    proptest!(crypto_fuzz_config(), |(bytes: Vec<u8>)| {
        prop_assume!(bytes.len() <= 16 * 1024);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fuzz.keystore");
        std::fs::write(&path, &bytes).expect("write");
        // Harden so Windows ACL check (if present) doesn't mask the parse path.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let _ = Keystore::load_from_path(&path);
    });
}

/// Encrypt/decrypt roundtrip holds for arbitrary plaintext and a strong password;
/// tampering any stored field must not decrypt to the original plaintext.
#[test]
fn prop_fuzz_encrypt_tamper_rejects() {
    use kanari_crypto::EncryptedData;
    // Every case runs the deliberately-slow Argon2id KDF (encrypt + tampered
    // decrypt), so keep the case count small; the tamper matrix, not the case
    // count, is what this test covers.
    let mut config = crypto_fuzz_config();
    config.cases = config.cases.min(4);
    proptest!(config, |(plaintext: Vec<u8>, tamper_idx: u8)| {
        prop_assume!(!plaintext.is_empty() && plaintext.len() <= 512);
        let password = "SecurePass123!xY9";
        let encrypted = encrypt_data(&plaintext, password).expect("encrypt");
        // Roundtrip correctness is covered by prop_fuzz_encryption_roundtrip;
        // skip a second KDF here.

        // Tamper one field at a time.
        let mut v = serde_json::to_value(&encrypted).unwrap();
        let fields = ["ciphertext", "nonce", "salt"];
        let field = fields[(tamper_idx as usize) % fields.len()];
        let original = v[field].as_str().unwrap().to_string();
        let mut chars: Vec<char> = original.chars().collect();
        if chars.is_empty() { return Ok(()); }
        let i = (tamper_idx as usize) % chars.len();
        let new_char = if chars[i] == 'A' { 'B' } else { 'A' };
        if new_char == chars[i] { return Ok(()); }
        chars[i] = new_char;
        v[field] = serde_json::json!(chars.into_iter().collect::<String>());
        if let Ok(tampered) = serde_json::from_value::<EncryptedData>(v) {
            // Either decrypt fails, or (astronomically unlikely) decrypts to different bytes.
            if let Ok(out) = decrypt_data(&tampered, password) {
                prop_assert_ne!(out, plaintext, "tampered field must not decrypt to original");
            }
        }
    });
}
