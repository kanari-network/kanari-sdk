// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Adversarial probes: forged bundles, confused imports, malformed verify
//! inputs. Every probe must either error or return `Ok(false)` — never
//! `Ok(true)`, never panic (a panic on attacker-controlled input is a
//! node-level DoS).

use kanari_crypto::keys::extract_raw_key;
use kanari_crypto::signatures::zk_authenticator::verify_zklogin_tx_signature;
use kanari_crypto::signatures::{sign_message, verify_signature};
use kanari_crypto::{
    CurveType, generate_keypair, keypair_from_private_key,
    keypair_from_seed as wallet_keypair_from_seed,
};

fn assert_never_true(result: Result<bool, kanari_crypto::SignatureError>, what: &str) {
    assert!(!matches!(result, Ok(true)), "must never verify: {what}");
}

#[test]
fn probe_verify_never_true_on_garbage() {
    let long = "A".repeat(10_000);
    let tagged_cases: Vec<String> = vec![
        "K256:0x".into(),
        "K256:".into(),
        "K256:0xZZZ".into(),
        "k256:0xabc".into(),
        "K256:0XABC".into(),
        " K256:0xabc".into(),
        "K256:0xabc ".into(),
        "MlKem768:0xabc".into(),
        "MlKem512:0xabc".into(),
        "MlKem1024:0xabc".into(),
        "ZkLogin:0xabc".into(),
        "Dilithium3:0xabc".into(),
        format!("K256:0x{long}"),
        format!("Nope:0x{long}"),
        "K256:0xabc:0xdef".into(),
        ":0xabc".into(),
        "K256".into(),
    ];
    let sig_cases: Vec<Vec<u8>> =
        vec![vec![], vec![0], vec![0u8; 64], vec![0xFF; 66], vec![0u8; 3_309]];
    for tagged in &tagged_cases {
        for sig in &sig_cases {
            assert_never_true(
                verify_signature(tagged, b"probe-message", sig),
                &format!("tagged={tagged:.40} sig_len={}", sig.len()),
            );
        }
    }
}

#[test]
fn probe_zklogin_admission_without_policy_rejects_everything() {
    // No admission policy is installed in this test process: every bundle
    // must be rejected before trust-root checks even run.
    let zero32 = "00".repeat(32);
    let zero897 = "00".repeat(1984);
    let zero666 = "00".repeat(3375);
    let mut jwt_bundle: Vec<u8> = Vec::new();
    jwt_bundle.extend_from_slice(br#"{"v":2,"auth":{"ephemeral_pubkey":""#);
    jwt_bundle.extend_from_slice(zero897.as_bytes());
    jwt_bundle.extend_from_slice(br#"","ephemeral_sig":""#);
    jwt_bundle.extend_from_slice(zero666.as_bytes());
    jwt_bundle.extend_from_slice(
        br#"","max_epoch":18446744073709551615,"kind":{"Jwt":{"jwt":"a.b.c","jwks":{"keys":[]},"iss":"https://accounts.google.com","aud":"x","randomness":""#,
    );
    jwt_bundle.extend_from_slice(zero32.as_bytes());
    jwt_bundle.extend_from_slice(br#"","salt":""#);
    jwt_bundle.extend_from_slice(zero32.as_bytes());
    jwt_bundle.extend_from_slice(b"\"}}}}");
    let bundles: Vec<Vec<u8>> = vec![
        vec![],
        b"not json".to_vec(),
        b"{}".to_vec(),
        br#"{"v":2,"auth":{}}"#.to_vec(),
        jwt_bundle,
    ];
    for bundle in &bundles {
        let res = verify_zklogin_tx_signature(
            "0x0000000000000000000000000000000000000000",
            b"txhash-probe",
            bundle,
        );
        assert!(
            res.is_err(),
            "no-policy admission must reject: {}",
            String::from_utf8_lossy(&bundle[..bundle.len().min(60)])
        );
    }
}

#[test]
fn probe_cross_curve_private_key_import_confusion() {
    let mlkem = generate_keypair(CurveType::MlKem768).unwrap();
    let dilithium = generate_keypair(CurveType::Dilithium3).unwrap();

    // ML-KEM key presented as Dilithium3 (and vice versa) must not import.
    assert!(keypair_from_private_key(&mlkem.private_key, CurveType::Dilithium3).is_err());
    assert!(keypair_from_private_key(&dilithium.private_key, CurveType::MlKem768).is_err());

    // Same-curve seed/pubkey swap: seed of A with public key of B.
    let other = generate_keypair(CurveType::MlKem768).unwrap();
    let seed_hex = extract_raw_key(&mlkem.private_key).split(':').next().unwrap();
    let swapped = format!("kanamlkem{seed_hex}:{}", other.public_key);
    assert!(keypair_from_private_key(&swapped, CurveType::MlKem768).is_err());

    // Truncated / prefix-only / empty / oversized imports fail closed.
    for bad in
        ["", "kanamlkem", "kanamlkem00", "kanamlkem00:zz", &"k".repeat(4096), &"k".repeat(200_000)]
    {
        assert!(keypair_from_private_key(bad, CurveType::MlKem768).is_err(), "input: {bad:.30}");
    }
}

#[test]
fn probe_mlkem_wallet_key_cannot_sign_or_verify() {
    for curve in [CurveType::MlKem512, CurveType::MlKem768, CurveType::MlKem1024] {
        let kp = generate_keypair(curve).unwrap();
        assert!(sign_message(&kp.private_key, b"probe", curve).is_err(), "{curve}");
        let tagged = format!("{curve}:{}", kp.public_key);
        assert_never_true(
            verify_signature(&tagged, b"probe", &[0u8; 64]),
            &format!("{curve} tagged"),
        );
    }
}

#[test]
fn probe_tampered_signatures_never_verify() {
    for curve in [CurveType::Dilithium3, CurveType::Ed25519, CurveType::K256] {
        let kp = generate_keypair(curve).unwrap();
        let msg = b"probe-message";
        let sig = sign_message(&kp.private_key, msg, curve).unwrap();
        let tagged = format!("{curve}:{}", kp.address);
        // Sanity: the genuine signature verifies (address forms differ per
        // curve; some verify against the public key instead — accept the
        // tagged-address route only where it applies).
        let genuine = verify_signature(&tagged, msg, &sig);
        let pub_tagged = format!("{curve}:{}", kp.public_key);
        let genuine_pub = verify_signature(&pub_tagged, msg, &sig);
        assert!(
            matches!(genuine, Ok(true)) || matches!(genuine_pub, Ok(true)),
            "{curve} genuine signature must verify via some tagged form"
        );

        let mut tampered = sig.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert_never_true(verify_signature(&tagged, msg, &tampered), &format!("{curve} tampered"));
        assert_never_true(
            verify_signature(&pub_tagged, msg, &tampered),
            &format!("{curve} tampered pub"),
        );

        let truncated = &sig[..sig.len() / 2];
        assert_never_true(verify_signature(&tagged, msg, truncated), &format!("{curve} truncated"));
        assert_never_true(
            verify_signature(&tagged, b"other-message", &sig),
            &format!("{curve} wrong msg"),
        );
    }
}

#[test]
fn probe_cross_curve_signature_confusion() {
    // A signature made under one curve must never verify under a tagged
    // address of another curve, even with matching key material lengths.
    let msg = b"probe-message";
    let k256 = generate_keypair(CurveType::K256).unwrap();
    let ed = generate_keypair(CurveType::Ed25519).unwrap();
    let dil = generate_keypair(CurveType::Dilithium3).unwrap();

    let sig_k256 = sign_message(&k256.private_key, msg, CurveType::K256).unwrap();
    let sig_ed = sign_message(&ed.private_key, msg, CurveType::Ed25519).unwrap();
    let sig_dil = sign_message(&dil.private_key, msg, CurveType::Dilithium3).unwrap();

    for (sig, wrong_tag) in [
        (&sig_k256, format!("Ed25519:{}", ed.public_key)),
        (&sig_ed, format!("K256:{}", k256.public_key)),
        (&sig_dil, format!("K256:{}", k256.public_key)),
        (&sig_k256, format!("Dilithium3:{}", dil.public_key)),
        (&sig_ed, format!("Dilithium3:{}", dil.public_key)),
    ] {
        assert_never_true(
            verify_signature(&wrong_tag, msg, sig),
            &wrong_tag[..wrong_tag.len().min(24)],
        );
    }
}

#[test]
fn probe_seed_derivation_domain_separation() {
    // Same seed material must not yield the same wallet key across curves.
    let seed = [3u8; 64];
    let a = wallet_keypair_from_seed(&seed, CurveType::MlKem768).unwrap();
    let b = wallet_keypair_from_seed(&seed, CurveType::Dilithium3).unwrap();
    let c = wallet_keypair_from_seed(&seed, CurveType::MlKem512).unwrap();
    assert_ne!(a.public_key, b.public_key);
    assert_ne!(a.public_key, c.public_key);
    assert_ne!(a.address, b.address);
}
