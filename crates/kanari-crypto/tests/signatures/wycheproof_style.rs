// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::{
    BatchVerificationItem, CurveType, generate_keypair,
    signatures::{sign_message, verify_batch_with_curve, verify_signature_with_curve},
};

fn assert_rejects_or_returns_false(
    public_key: &str,
    message: &[u8],
    signature: &[u8],
    curve: CurveType,
) {
    // Fail-closed means either a typed rejection or `false`; malformed keys
    // legitimately produce `InvalidPublicKey` on some curves.
    let result = verify_signature_with_curve(public_key, message, signature, curve);
    assert!(
        matches!(&result, Err(_) | Ok(false)),
        "curve={curve:?} public_key={public_key} signature={} result={result:?}",
        hex::encode(signature)
    );
}

#[test]
fn ed25519_weak_key_forgery_is_rejected_by_strict_verification() {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    // Compressed identity point (`A = 0`) and `R = B`, `S = 1`. For a weak key
    // the verification equation becomes `[S]B = R`, so this signature is
    // accepted by non-strict verifiers for *any* message.
    let mut weak_public = [0u8; 32];
    weak_public[0] = 0x01;
    let mut forged_signature = [0u8; 64];
    let base_point =
        hex::decode("5866666666666666666666666666666666666666666666666666666666666666").unwrap();
    forged_signature[..32].copy_from_slice(&base_point);
    forged_signature[32] = 0x01; // S = 1, little-endian

    let verifying_key = VerifyingKey::from_bytes(&weak_public).unwrap();
    assert!(verifying_key.is_weak());
    assert!(
        verifying_key
            .verify(b"weak key forgery", &Signature::from_bytes(&forged_signature))
            .is_ok(),
        "fixture must be accepted by non-strict verification to prove the hardening"
    );

    // The Kanari API uses `verify_strict` and rejects the weak key.
    assert!(
        !verify_signature_with_curve(
            &hex::encode(weak_public),
            b"weak key forgery",
            &forged_signature,
            CurveType::Ed25519,
        )
        .unwrap(),
        "strict verification must reject the small-order public key"
    );

    // The batch API is hardened the same way before curve work.
    let weak_address = hex::encode(weak_public);
    let item = BatchVerificationItem::new(&weak_address, b"weak key forgery", &forged_signature);
    assert!(verify_batch_with_curve(&[item], CurveType::Ed25519).is_err());
}

#[test]
fn ecdsa_high_s_twin_and_trailing_der_are_rejected() {
    // DER is canonical and S is normalized low on both curves. Flipping S to
    // `n - s` must not produce a second accepted signature for the same key.
    let private_hex = hex::encode([0x42u8; 32]);
    let message = b"low-s parity";

    let k256_key =
        kanari_crypto::keys::keypair_from_private_key(&private_hex, CurveType::K256).unwrap();
    let k256_low = sign_message(&private_hex, message, CurveType::K256).unwrap();
    let parsed = k256::ecdsa::Signature::from_der(&k256_low).unwrap();
    let high =
        k256::ecdsa::Signature::from_scalars(parsed.r().to_bytes(), (-parsed.s()).to_bytes())
            .unwrap();
    assert_rejects_or_returns_false(
        &k256_key.public_key,
        message,
        high.to_der().as_bytes(),
        CurveType::K256,
    );
    let mut trailing = k256_low.clone();
    trailing.push(0x00);
    assert_rejects_or_returns_false(&k256_key.public_key, message, &trailing, CurveType::K256);

    let p256_key =
        kanari_crypto::keys::keypair_from_private_key(&private_hex, CurveType::P256).unwrap();
    let p256_low = sign_message(&private_hex, message, CurveType::P256).unwrap();
    let parsed = p256::ecdsa::Signature::from_der(&p256_low).unwrap();
    let high =
        p256::ecdsa::Signature::from_scalars(parsed.r().to_bytes(), (-parsed.s()).to_bytes())
            .unwrap();
    assert_rejects_or_returns_false(
        &p256_key.public_key,
        message,
        high.to_der().as_bytes(),
        CurveType::P256,
    );
    let mut trailing = p256_low;
    trailing.push(0x00);
    assert_rejects_or_returns_false(&p256_key.public_key, message, &trailing, CurveType::P256);
}

#[test]
fn raw_adversarial_inputs_never_panic_or_verify() {
    let keypair = generate_keypair(CurveType::K256).unwrap();
    let message = b"raw adversarial corpus";
    let public_keys: &[&str] = &[
        &keypair.public_key,
        "00",
        "02",
        "02ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "04",
        &hex::encode([0u8; 32]), // x-only is no longer accepted for ECDSA
        &"ff".repeat(64),
    ];
    let signatures: &[&[u8]] = &[
        &[],
        &[0x30],
        &[0x30, 0x00],
        &[0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01],
        &[0u8; 64],
        &[0xffu8; 72],
    ];

    for public_key in public_keys {
        for signature in signatures {
            for curve in [CurveType::K256, CurveType::P256, CurveType::Ed25519] {
                assert_rejects_or_returns_false(public_key, message, signature, curve);
            }
        }
    }
}

#[test]
fn wycheproof_style_ecdsa_der_edge_cases_fail_closed() {
    let edge_cases: &[&[u8]] = &[
        b"",
        &[0x30],
        &[0x30, 0x00],
        &[0x30, 0x06, 0x02, 0x01, 0x01, 0x02],
        &[0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x00],
        &[0x30, 0x08, 0x02, 0x02, 0x00, 0x00, 0x02, 0x02, 0x00, 0x01],
        &[0x30, 0x08, 0x02, 0x02, 0x80, 0x00, 0x02, 0x02, 0x00, 0x01],
        &[0x30, 0x81, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01],
    ];

    for curve in [CurveType::K256, CurveType::P256] {
        let keypair = generate_keypair(curve).unwrap();
        let message = b"wycheproof style ecdsa der policy";

        for signature in edge_cases {
            assert_rejects_or_returns_false(&keypair.public_key, message, signature, curve);
        }
    }
}

#[test]
fn k256_and_p256_parallel_batch_verify_valid_and_reject_invalid_items() {
    for curve in [CurveType::K256, CurveType::P256] {
        let keypairs = [
            generate_keypair(curve).unwrap(),
            generate_keypair(curve).unwrap(),
            generate_keypair(curve).unwrap(),
            generate_keypair(curve).unwrap(),
        ];
        let messages: [&[u8]; 4] =
            [b"ecdsa-batch-0", b"ecdsa-batch-1", b"ecdsa-batch-2", b"ecdsa-batch-3"];
        let signatures: Vec<Vec<u8>> = keypairs
            .iter()
            .zip(messages)
            .map(|(keypair, message)| sign_message(&keypair.private_key, message, curve).unwrap())
            .collect();

        let valid_items: Vec<BatchVerificationItem<'_>> = keypairs
            .iter()
            .zip(messages)
            .zip(signatures.iter())
            .map(|((keypair, message), signature)| {
                BatchVerificationItem::new(&keypair.public_key, message, signature)
            })
            .collect();

        assert!(verify_batch_with_curve(&valid_items, curve).unwrap());

        let wrong_message_items: Vec<BatchVerificationItem<'_>> = keypairs
            .iter()
            .zip(signatures.iter())
            .map(|(keypair, signature)| {
                BatchVerificationItem::new(&keypair.public_key, b"wrong message", signature)
            })
            .collect();

        assert!(!verify_batch_with_curve(&wrong_message_items, curve).unwrap());
    }
}

#[test]
fn batch_verification_rejects_resource_abuse_before_curve_parsing() {
    let keypair = generate_keypair(CurveType::Ed25519).unwrap();
    let message = b"small message";
    let signature = sign_message(&keypair.private_key, message, CurveType::Ed25519).unwrap();

    let huge_public_key = "a".repeat(9 * 1024);
    let huge_message = vec![0u8; 16 * 1024 * 1024 + 1];
    let huge_signature = vec![0u8; 64 * 1024 + 1];

    for item in [
        BatchVerificationItem::new(&huge_public_key, message, &signature),
        BatchVerificationItem::new(&keypair.public_key, &huge_message, &signature),
        BatchVerificationItem::new(&keypair.public_key, message, &huge_signature),
    ] {
        assert!(verify_batch_with_curve(&[item], CurveType::Ed25519).is_err());
    }
}

#[test]
fn direct_verification_rejects_oversized_inputs_before_curve_parsing() {
    let keypair = generate_keypair(CurveType::Ed25519).unwrap();
    let message = b"small message";
    let signature = sign_message(&keypair.private_key, message, CurveType::Ed25519).unwrap();
    let huge_public_key = "a".repeat(9 * 1024);
    let huge_message = vec![0u8; 16 * 1024 * 1024 + 1];

    assert!(
        verify_signature_with_curve(&huge_public_key, message, &signature, CurveType::Ed25519)
            .is_err()
    );
    assert!(
        verify_signature_with_curve(
            &keypair.public_key,
            &huge_message,
            &signature,
            CurveType::Ed25519,
        )
        .is_err()
    );
}
