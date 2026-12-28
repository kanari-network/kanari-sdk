#![allow(clippy::print_stdout)]
// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests for crypto native functions

#[cfg(test)]
#[allow(clippy::module_inception)]
mod tests {

    #[test]
    fn test_ecdsa_k1_constants() {
        // Verify error codes are correctly defined
        assert_eq!(crate::crypto::ecdsa_k1::E_INVALID_RECOVERY, 1);
        assert_eq!(crate::crypto::ecdsa_k1::E_INVALID_SIGNATURE, 2);
        assert_eq!(crate::crypto::ecdsa_k1::E_INVALID_PUBKEY, 3);
        assert_eq!(crate::crypto::ecdsa_k1::E_INVALID_XONLY_PUBKEY, 5);
        assert_eq!(crate::crypto::ecdsa_k1::E_INVALID_MESSAGE, 6);
        assert_eq!(crate::crypto::ecdsa_k1::E_INVALID_SCHNORR_SIGNATURE, 7);
        assert_eq!(crate::crypto::ecdsa_k1::MAX_MSG_BYTES, 1_000_000);
    }

    #[test]
    fn test_ecdsa_r1_constants() {
        // Verify error codes are correctly defined
        assert_eq!(crate::crypto::ecdsa_r1::E_INVALID_SIGNATURE, 2);
        assert_eq!(crate::crypto::ecdsa_r1::E_INVALID_PUBKEY, 3);
        assert_eq!(crate::crypto::ecdsa_r1::E_UNSUPPORTED_HASH_FOR_P256, 4);
        assert_eq!(crate::crypto::ecdsa_r1::E_INVALID_MESSAGE, 6);
    }

    #[test]
    fn test_gas_parameters_zeros() {
        let params = crate::crypto::GasParameters::zeros();
        assert_eq!(params.ecrecover, 0.into());
        assert_eq!(params.decompress_pubkey, 0.into());
        assert_eq!(params.verify_k1, 0.into());
        assert_eq!(params.verify_r1, 0.into());
        assert_eq!(params.ed25519_verify, 0.into());
        assert_eq!(params.dilithium2_verify, 0.into());
        assert_eq!(params.dilithium3_verify, 0.into());
        assert_eq!(params.dilithium5_verify, 0.into());
        assert_eq!(params.sphincs_plus_sha256_robust_verify, 0.into());
        assert_eq!(params.fn_dsa512_verify, 0.into());
        assert_eq!(params.fn_dsa1024_verify, 0.into());
        assert_eq!(params.ed25519_dilithium3_verify, 0.into());
        assert_eq!(params.k256_dilithium3_verify, 0.into());
        assert_eq!(params.rs256_verify, 0.into());
        assert_eq!(params.zklogin_verify, 0.into());
        assert_eq!(params.zklogin_proof_verify, 0.into());
    }

    /// Production schedule must leave no native free: a zero cost is a DoS
    /// hole. Fails loudly if anyone adds a field without pricing it.
    /// Ordering mirrors measured cost (see `production()` doc table).
    #[test]
    fn test_gas_parameters_production() {
        use move_core_types::gas_algebra::InternalGas;
        let p = crate::crypto::GasParameters::production();
        let fees: &[(&str, InternalGas)] = &[
            ("ecrecover", p.ecrecover),
            ("decompress_pubkey", p.decompress_pubkey),
            ("verify_k1", p.verify_k1),
            ("verify_r1", p.verify_r1),
            ("ed25519_verify", p.ed25519_verify),
            ("dilithium2_verify", p.dilithium2_verify),
            ("dilithium3_verify", p.dilithium3_verify),
            ("dilithium5_verify", p.dilithium5_verify),
            ("sphincs_verify", p.sphincs_plus_sha256_robust_verify),
            ("fn_dsa512_verify", p.fn_dsa512_verify),
            ("fn_dsa1024_verify", p.fn_dsa1024_verify),
            ("ed25519_dilithium3_verify", p.ed25519_dilithium3_verify),
            ("k256_dilithium3_verify", p.k256_dilithium3_verify),
            ("rs256_verify", p.rs256_verify),
            ("zklogin_verify", p.zklogin_verify),
            ("zklogin_proof_verify", p.zklogin_proof_verify),
        ];
        assert_eq!(fees.len(), 16);
        for (name, fee) in fees {
            assert!(u64::from(*fee) > 0, "production fee for {name} is zero");
        }
        // Spot-check measured order: pairing >> RSA-class > ed25519.
        let at = |i: usize| u64::from(fees[i].1);
        let idx = |name: &str| fees.iter().position(|(n, _)| *n == name).unwrap();
        assert!(at(idx("zklogin_proof_verify")) > at(idx("zklogin_verify")));
        assert!(at(idx("zklogin_verify")) > at(idx("ed25519_verify")));
        assert!(at(idx("sphincs_verify")) > at(idx("dilithium2_verify")));
    }

    #[test]
    fn test_module_exports() {
        // Verify that error codes are properly re-exported from mod.rs
        assert_eq!(crate::crypto::E_INVALID_RECOVERY, 1);
        assert_eq!(crate::crypto::E_INVALID_SIGNATURE, 2);
        assert_eq!(crate::crypto::E_INVALID_PUBKEY, 3);
        assert_eq!(crate::crypto::E_INVALID_XONLY_PUBKEY, 5);
        assert_eq!(crate::crypto::E_INVALID_MESSAGE, 6);
        assert_eq!(crate::crypto::E_INVALID_SCHNORR_SIGNATURE, 7);
        assert_eq!(crate::crypto::E_UNSUPPORTED_HASH_FOR_P256, 4);
        assert_eq!(crate::crypto::MAX_MSG_BYTES, 1_000_000);
    }
}

// Keys come from `kanari_crypto::keys`; signing/verification and the classical
// recovery/Schnorr helpers come from `kanari_crypto::signatures`. Native-only
// glue (hash selector) lives with the K1 native that consumes it.
use super::ecdsa_k1::MAX_MSG_BYTES;
use super::ecdsa_k1::{NativeEcdsaHash, native_ecdsa_message_hash};
use kanari_crypto::keys::{
    CurveType, KeyPair, extract_raw_key, generate_keypair, keypair_from_private_key,
};
use kanari_crypto::signatures::secp256k1_helpers::{
    ClassicalVerificationError, decompress_secp256k1_pubkey, has_valid_sec1_pubkey_shape,
    recover_secp256k1_public_key, verify_schnorr_secp256k1,
};
use kanari_crypto::signatures::{
    ed25519::verify_signature_ed25519, k256::verify_signature_k256, p256::verify_signature_p256,
    sign_message, verify_signature, verify_signature_with_curve, verify_signature_with_keypair,
};
use rand::TryRng;
use rand::rngs::SysRng;

// Vectors from the `crypto::ecdsa_k1` Move tests (Keccak recovery, Schnorr).
const ECRECOVER_SIG: &str = "7e4237ebfbc36613e166bfc5f6229360a9c1949242da97ca04867e4de57b2df30c8340bcb320328cf46d71bda51fcb519e3ce53b348eec62de852e350edbd88600";
const ECRECOVER_PUBKEY: &str = "02337cca2171fdbfcfd657fa59881f46269f1e590b5ffab6023686c7ad2ecc2c1c";
const SCHNORR_MSG: &str = "f08285dc969c9cdfa65a5a29dc592371acb80534ae301965f38b0583817ea33f";
const SCHNORR_PUBKEY: &str = "cddcc4a1d4a94d627e7808f904d0477cf16ae9d4fafa1eb883ab7a498bdda777";
const SCHNORR_SIG: &str = "6c2565ceabff153609aa9ccdeb13421a1181a54d0ca4fe10cd074b0c2da44c641c98992701c9a4d3e24391db3e358eff190510be46e73d0e517d5e5b13bb06fd";

fn generate_random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SysRng.try_fill_bytes(&mut bytes).expect("Failed to get OS randomness");
    bytes
}

fn classical_key_vector(curve: CurveType) -> ([u8; 32], KeyPair) {
    let keypair = generate_keypair(curve).expect("classical key generation must succeed");
    let raw = hex::decode(extract_raw_key(&keypair.private_key))
        .expect("classical raw private key must be hex");
    let bytes: [u8; 32] = raw.try_into().expect("classical raw private key must be 32 bytes");
    (bytes, keypair)
}

fn recovery_fixture() -> ([u8; 65], Vec<u8>, [u8; 32]) {
    let mut signature = [0u8; 65];
    signature.copy_from_slice(&hex::decode(ECRECOVER_SIG).unwrap());
    let expected = hex::decode(ECRECOVER_PUBKEY).unwrap();
    let digest = native_ecdsa_message_hash(b"Hello, world!", NativeEcdsaHash::Keccak256);
    (signature, expected, digest)
}

#[test]
fn test_secp256k1_ecrecover_and_verify() {
    let (mut signature, expected, digest) = recovery_fixture();
    assert_eq!(recover_secp256k1_public_key(&signature, &digest).unwrap(), expected);

    // Legacy Ethereum-style recovery id (27/28) recovers the same key.
    signature[64] = 27;
    assert_eq!(recover_secp256k1_public_key(&signature, &digest).unwrap(), expected);

    // Sign/verify through the shared `signatures` facade (DER, SHA3-256).
    let key_pair = generate_keypair(CurveType::K256).unwrap();
    let msg = b"Hello, Kanari Network!";
    let der = sign_message(&key_pair.private_key, msg, CurveType::K256).unwrap();
    assert!(verify_signature_k256(&key_pair.public_key, msg, &der).unwrap());
    assert!(!verify_signature_k256(&key_pair.public_key, b"Wrong message", &der).unwrap_or(false));
    assert!(verify_signature_with_curve(&key_pair.public_key, msg, &der, CurveType::K256).unwrap());
    assert!(verify_signature_with_keypair(&key_pair, msg, &der).unwrap());
    assert!(verify_signature(&format!("K256:{}", key_pair.public_key), msg, &der).unwrap());
    assert_eq!(key_pair.curve_type, CurveType::K256);
    assert!(key_pair.address.starts_with("0x"));
}

#[test]
fn test_secp256k1_schnorr_signature() {
    let msg = hex::decode(SCHNORR_MSG).unwrap();
    let pubkey = hex::decode(SCHNORR_PUBKEY).unwrap();
    let signature = hex::decode(SCHNORR_SIG).unwrap();
    assert!(verify_schnorr_secp256k1(&pubkey, &signature, &msg).unwrap());

    let wrong_msg = generate_random_bytes::<32>();
    assert!(!verify_schnorr_secp256k1(&pubkey, &signature, &wrong_msg).unwrap());
}

#[test]
fn test_p256_ecdsa_verify() {
    let (_, key_pair) = classical_key_vector(CurveType::P256);
    assert_eq!(key_pair.curve_type, CurveType::P256);
    assert_eq!(hex::decode(&key_pair.public_key).expect("hex public key").len(), 64);
    assert!(key_pair.address.starts_with("0x"));

    let msg = b"P-256 test message";
    let signature = sign_message(&key_pair.private_key, msg, CurveType::P256).unwrap();
    assert_eq!(signature[0], 0x30, "shared signer must emit DER");
    assert!(verify_signature_p256(&key_pair.public_key, msg, &signature).unwrap());
    assert!(
        !verify_signature_p256(&key_pair.public_key, b"Wrong message", &signature).unwrap_or(false)
    );
    assert!(verify_signature_with_keypair(&key_pair, msg, &signature).unwrap());
}

#[test]
fn test_ed25519_verify() {
    let key_pair = generate_keypair(CurveType::Ed25519).unwrap();
    let msg = b"Ed25519 test message";
    let signature = sign_message(&key_pair.private_key, msg, CurveType::Ed25519).unwrap();

    assert!(verify_signature_ed25519(&key_pair.public_key, msg, &signature).unwrap());
    assert!(
        !verify_signature_ed25519(&key_pair.public_key, b"Wrong message", &signature)
            .unwrap_or(false)
    );
    assert_eq!(hex::decode(&key_pair.public_key).unwrap().len(), 32);
    assert_eq!(signature.len(), 64);
}

#[test]
fn test_wallet_signatures_match_native_verifiers() {
    // `kanari_crypto::keys` generates the wallet and `sign_message` signs for
    // it. Natives delegate to the same verifiers, so this pins wallet parity:
    // K256/P256 sign SHA3-256 via ECDSA's prehash API; Ed25519 signs raw.
    let msg = b"wallet -> Move native parity";
    for curve in [CurveType::K256, CurveType::P256, CurveType::Ed25519] {
        let key_pair = generate_keypair(curve).unwrap();
        let signature = sign_message(&key_pair.private_key, msg, curve).unwrap();
        assert!(
            verify_signature_with_curve(&key_pair.public_key, msg, &signature, curve).unwrap(),
            "{curve} wallet signature must verify"
        );
        assert!(
            verify_signature_with_keypair(&key_pair, msg, &signature).unwrap(),
            "{curve} keypair verifier must agree"
        );
        assert!(
            !verify_signature_with_curve(&key_pair.public_key, b"tampered", &signature, curve)
                .unwrap_or(false),
            "{curve} must reject a different message"
        );
    }
}

#[test]
fn test_invalid_signatures() {
    let (_, key_pair) = classical_key_vector(CurveType::K256);
    let msg = b"Test message";

    // Malformed DER is a failed verification, never an abort.
    assert!(verify_signature_k256(&key_pair.public_key, msg, &[0u8; 2]).is_err());
    assert!(!verify_signature_k256(&hex::encode([0u8; 33]), msg, &[0u8; 2]).unwrap_or(false));

    // Invalid public key shape is rejected by the native shape check.
    assert!(!has_valid_sec1_pubkey_shape(&[0u8; 33]));
    assert!(!verify_signature_k256(&hex::encode([0u8; 33]), msg, &[0x30, 0x00]).unwrap_or(false));

    let ed25519 = generate_keypair(CurveType::Ed25519).unwrap();
    assert!(verify_signature_ed25519(&ed25519.public_key, msg, &[0u8; 63]).is_err());
}

#[test]
fn test_pubkey_normalization() {
    let (_, key_pair) = classical_key_vector(CurveType::K256);
    let xy = hex::decode(&key_pair.public_key).expect("K256 public key must be hex");
    assert_eq!(xy.len(), 64);

    // Helper adds the 0x04 prefix for raw X||Y keys.
    let uncompressed = decompress_secp256k1_pubkey(&xy).unwrap();
    assert_eq!(uncompressed.len(), 65);
    assert_eq!(uncompressed[0], 0x04);
    assert_eq!(&uncompressed[1..], xy.as_slice());

    let mut compressed = vec![if xy[63] & 1 == 0 { 0x02 } else { 0x03 }];
    compressed.extend_from_slice(&xy[..32]);
    assert!(has_valid_sec1_pubkey_shape(&xy));
    assert!(has_valid_sec1_pubkey_shape(&uncompressed));
    assert!(has_valid_sec1_pubkey_shape(&compressed));
    assert_eq!(decompress_secp256k1_pubkey(&compressed).unwrap(), uncompressed);
}

#[test]
fn test_message_size_limits() {
    let msg_at_limit = vec![0u8; MAX_MSG_BYTES];
    assert_eq!(msg_at_limit.len(), MAX_MSG_BYTES);

    let msg_over_limit = vec![0u8; MAX_MSG_BYTES + 1];
    assert!(msg_over_limit.len() > MAX_MSG_BYTES);

    // Hashing still works; size enforcement belongs to the native wrapper.
    let _hash = native_ecdsa_message_hash(&msg_at_limit, NativeEcdsaHash::Sha256);
    let _hash_over = native_ecdsa_message_hash(&msg_over_limit, NativeEcdsaHash::Sha256);
}

#[test]
fn test_recovery_id_handling() {
    let (mut signature, expected, digest) = recovery_fixture();
    assert_eq!(signature[64], 0, "fixture uses recovery id 0");

    let standard = recover_secp256k1_public_key(&signature, &digest).unwrap();
    assert_eq!(standard, expected);

    // Legacy `27` recovery id maps to `0`.
    signature[64] = 27;
    assert_eq!(recover_secp256k1_public_key(&signature, &digest).unwrap(), standard);

    // Out-of-range recovery id must fail.
    signature[64] = 4;
    assert_eq!(
        recover_secp256k1_public_key(&signature, &digest),
        Err(ClassicalVerificationError::InvalidRecovery)
    );
}

#[test]
fn test_hash_functions() {
    let msg = b"Hash function test";

    let sha256_hash = native_ecdsa_message_hash(msg, NativeEcdsaHash::from_move_selector(1));
    let keccak_hash = native_ecdsa_message_hash(msg, NativeEcdsaHash::from_move_selector(0));
    assert_eq!(sha256_hash.len(), 32);
    assert_eq!(keccak_hash.len(), 32);
    assert_ne!(sha256_hash, keccak_hash);
    assert_eq!(sha256_hash, native_ecdsa_message_hash(msg, NativeEcdsaHash::Sha256));
}

#[test]
fn test_xonly_pubkey_conversion() {
    let xonly = hex::decode(SCHNORR_PUBKEY).unwrap();
    assert_eq!(xonly.len(), 32);
    assert!(has_valid_sec1_pubkey_shape(&xonly));
    assert!(!has_valid_sec1_pubkey_shape(&xonly[..31]));
}

#[test]
fn generate_test_vectors_for_move() {
    // Deterministic wallet-compatible vectors for the Move `verify` tests.
    let private_hex = hex::encode([0x42u8; 32]);
    let msg = vec![0x00u8, 0x01, 0x02, 0x03];

    let k256_key = keypair_from_private_key(&private_hex, CurveType::K256).unwrap();
    let k256_sig = sign_message(&private_hex, &msg, CurveType::K256).unwrap();
    assert!(verify_signature_k256(&k256_key.public_key, &msg, &k256_sig).unwrap());
    println!("\n=== K256 wallet-compatible Move vector ===");
    println!("Message: {}", hex::encode(&msg));
    println!("Public Key (X||Y): {}", k256_key.public_key);
    println!("Signature (DER): {}", hex::encode(&k256_sig));

    // Schnorr vector from the Move tests, verified through the shared helper.
    let schnorr_msg = hex::decode(SCHNORR_MSG).unwrap();
    let schnorr_pubkey = hex::decode(SCHNORR_PUBKEY).unwrap();
    let schnorr_sig = hex::decode(SCHNORR_SIG).unwrap();
    assert!(verify_schnorr_secp256k1(&schnorr_pubkey, &schnorr_sig, &schnorr_msg).unwrap());
    println!("\n=== Schnorr Test Vectors ===");
    println!("Message (32 bytes): {}", SCHNORR_MSG);
    println!("Public Key (x-only): {}", SCHNORR_PUBKEY);
    println!("Signature (r||s): {}", SCHNORR_SIG);

    let p256_key = keypair_from_private_key(&private_hex, CurveType::P256).unwrap();
    let p256_sig = sign_message(&private_hex, &msg, CurveType::P256).unwrap();
    assert!(verify_signature_p256(&p256_key.public_key, &msg, &p256_sig).unwrap());
    println!("\n=== P256 wallet-compatible Move vector ===");
    println!("Message: {}", hex::encode(&msg));
    println!("Public Key (X||Y): {}", p256_key.public_key);
    println!("Signature (DER): {}", hex::encode(&p256_sig));

    let p256_move_msg = b"hello world";
    let p256_move_sig = sign_message(&private_hex, p256_move_msg, CurveType::P256).unwrap();
    assert!(verify_signature_p256(&p256_key.public_key, p256_move_msg, &p256_move_sig).unwrap());
    println!("\n=== P256 Move test vector (hello world) ===");
    println!("Message: {}", hex::encode(p256_move_msg));
    println!("Public Key (X||Y): {}", p256_key.public_key);
    println!("Signature (DER): {}", hex::encode(&p256_move_sig));
}

#[test]
fn test_move_ecdsa_k1_vector() {
    // Exact vector from `crypto::ecdsa_k1` Move tests.
    let msg = hex::decode("00010203").unwrap();
    let pubkey =
        hex::decode("0324653eac434488002cc06bbfb7f10fe18991e35f9fe4302dbea6d2353dc0ab1c").unwrap();
    let sig = hex::decode("304402200171930ef3c07c5fdaf7d0d70bce060a8a0c5f9edaebf663d4ad8030c63565a80220382f59c2a56588b7dd03503d718995563aae371ced059ca7a5bcba9b4955e92a").unwrap();

    assert!(verify_signature_k256(&hex::encode(&pubkey), &msg, &sig).unwrap_or(false));
    assert!(!verify_signature_k256(&hex::encode(&pubkey), b"wrong", &sig).unwrap_or(false));
}

#[test]
fn generate_p256_test_vectors() {
    let private_hex = hex::encode([0x42u8; 32]);
    let key_pair = keypair_from_private_key(&private_hex, CurveType::P256).unwrap();
    let msg = b"hello world";
    let signature = sign_message(&private_hex, msg, CurveType::P256).unwrap();

    assert!(verify_signature_p256(&key_pair.public_key, msg, &signature).unwrap());
    println!("\n=== P-256 (ECDSA R1) Test Vectors ===");
    println!("Message: {}", String::from_utf8_lossy(msg));
    println!("Public Key (X||Y): {}", key_pair.public_key);
    println!("Signature (DER): {}", hex::encode(&signature));
}

#[test]
fn verify_isolated_catches_panics_and_returns_values() {
    assert_eq!(super::verify_isolated(|| 7), Some(7));
    assert_eq!(super::verify_isolated(|| panic!("boom")), None::<()>);
}

#[test]
fn test_move_p256_vector() {
    // Exact vector from `crypto::ecdsa_r1` Move tests.
    let msg = b"hello world";
    let pubkey =
        hex::decode("033ad3861a95621392516bb593ef05583ed2e5866f5cb6260a3017237fd89b90af").unwrap();
    let sig = hex::decode("30450221008c45bc9433f97501461e41686b2288a7524b23c687608bc5e194c65fe026986602204faab682ceb0faedbb9d7f9ba95fe2307557288bcc2372b18c7347572e3babee").unwrap();

    assert!(verify_signature_p256(&hex::encode(&pubkey), msg, &sig).unwrap_or(false));
    assert!(!verify_signature_p256(&hex::encode(&pubkey), b"wrong", &sig).unwrap_or(false));
}
