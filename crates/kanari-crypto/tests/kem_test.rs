// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use kanari_crypto::keys::{
    MLKEM768_CIPHERTEXT_BYTES, MLKEM768_PRIVATE_KEY_BYTES, MLKEM768_PUBLIC_KEY_BYTES,
    MLKEM768_SHARED_SECRET_BYTES, MlKemLevel, decapsulate, decapsulate_with_level, encapsulate,
    encapsulate_signed, encapsulate_with_level, extract_raw_key, generate_keypair_with_level,
    generate_mlkem_keypair, generate_mnemonic, mlkem_keypair_from_seed, verify_encapsulation,
};
use kanari_crypto::{
    CurveType, generate_keypair as generate_wallet_keypair,
    keypair_from_mnemonic as wallet_keypair_from_mnemonic,
    keypair_from_private_key as wallet_keypair_from_private_key,
    keypair_from_seed as wallet_keypair_from_seed,
};

#[test]
fn kem_roundtrip() {
    let kp = generate_mlkem_keypair().unwrap();
    assert_eq!(kp.public_key.len(), MLKEM768_PUBLIC_KEY_BYTES);
    assert_eq!(kp.private_key.len(), MLKEM768_PRIVATE_KEY_BYTES);

    let enc = encapsulate(&kp.public_key).unwrap();
    assert_eq!(enc.ciphertext.len(), MLKEM768_CIPHERTEXT_BYTES);
    assert_eq!(enc.shared_secret.len(), MLKEM768_SHARED_SECRET_BYTES);

    let dec = decapsulate(&kp.private_key, &enc.ciphertext).unwrap();
    assert_eq!(*enc.shared_secret, *dec);
}

#[test]
fn kem_different_keys_differ() {
    let kp1 = generate_mlkem_keypair().unwrap();
    let kp2 = generate_mlkem_keypair().unwrap();
    let enc = encapsulate(&kp1.public_key).unwrap();
    let dec = decapsulate(&kp2.private_key, &enc.ciphertext).unwrap();
    assert_ne!(*enc.shared_secret, *dec);
}

#[test]
fn kem_seed_derivation_is_deterministic() {
    let seed = [7u8; MLKEM768_PRIVATE_KEY_BYTES];
    let kp1 = mlkem_keypair_from_seed(&seed).unwrap();
    let kp2 = mlkem_keypair_from_seed(&seed).unwrap();
    assert_eq!(kp1.public_key, kp2.public_key);
    assert_eq!(*kp1.private_key, *kp2.private_key);

    let enc = encapsulate(&kp1.public_key).unwrap();
    let dec = decapsulate(&kp1.private_key, &enc.ciphertext).unwrap();
    assert_eq!(*enc.shared_secret, *dec);
}

#[test]
fn kem_seed_wrong_length_fails() {
    assert!(mlkem_keypair_from_seed(&[0u8; 32]).is_err());
    assert!(mlkem_keypair_from_seed(&[]).is_err());
}

#[test]
fn kem_signed_encapsulation_verifies() {
    let recipient = generate_mlkem_keypair().unwrap();
    let signer = generate_wallet_keypair(CurveType::Dilithium3).unwrap();
    // PQC private keys are `prefix + seed_hex + ":" + pubkey_hex`.
    let seed_hex = extract_raw_key(&signer.private_key).split(':').next().unwrap();
    let signer_seed = hex::decode(seed_hex).unwrap();
    let signer_pub = hex::decode(&signer.public_key).unwrap();

    let (enc, signature) = encapsulate_signed(&recipient.public_key, &signer_seed).unwrap();
    let valid =
        verify_encapsulation(&recipient.public_key, &enc.ciphertext, &signature, &signer_pub)
            .unwrap();
    assert!(valid);

    // Tampered ciphertext must not verify.
    let mut bad_ct = enc.ciphertext.clone();
    bad_ct[0] ^= 0xFF;
    let valid_bad =
        verify_encapsulation(&recipient.public_key, &bad_ct, &signature, &signer_pub).unwrap();
    assert!(!valid_bad);

    // A different signer must not verify.
    let other = generate_wallet_keypair(CurveType::Dilithium3).unwrap();
    let other_pub = hex::decode(&other.public_key).unwrap();
    let valid_other =
        verify_encapsulation(&recipient.public_key, &enc.ciphertext, &signature, &other_pub)
            .unwrap();
    assert!(!valid_other);
}

#[test]
fn kem_all_parameter_sets_roundtrip() {
    for level in [MlKemLevel::MlKem512, MlKemLevel::MlKem768, MlKemLevel::MlKem1024] {
        let kp = generate_keypair_with_level(level).unwrap();
        assert_eq!(kp.public_key.len(), level.public_key_bytes(), "{level:?}");
        assert_eq!(kp.private_key.len(), 64, "{level:?}");

        let enc = encapsulate_with_level(level, &kp.public_key).unwrap();
        assert_eq!(enc.ciphertext.len(), level.ciphertext_bytes(), "{level:?}");

        let dec = decapsulate_with_level(level, &kp.private_key, &enc.ciphertext).unwrap();
        assert_eq!(*enc.shared_secret, *dec, "{level:?}");
        assert_eq!(level.curve_type().to_string().contains("MlKem"), true);
    }
}

#[test]
fn mlkem_wallet_keypair_format_matches_pqc() {
    // Same wallet format as the Dilithium keys: `kanamlkem` + seed_hex +
    // ":" + pubkey_hex, SHA3 address, tagged-address roundtrip.
    let cases = [
        (CurveType::MlKem512, 800usize),
        (CurveType::MlKem768, 1_184),
        (CurveType::MlKem1024, 1_568),
    ];
    for (curve, public_bytes) in cases {
        let kp = generate_wallet_keypair(curve).unwrap();
        assert_eq!(kp.curve_type, curve);
        assert!(kp.private_key.starts_with("kanamlkem"), "{curve}");
        assert_eq!(kp.public_key.len(), public_bytes * 2, "{curve}");
        assert!(kp.address.starts_with("0x") && kp.address.len() == 66, "{curve}");
        assert_eq!(kp.tagged_address(), format!("{curve}:{}", kp.public_key));

        // Private-key import reproduces the same wallet.
        let imported = wallet_keypair_from_private_key(&kp.private_key, curve).unwrap();
        assert_eq!(imported.public_key, kp.public_key, "{curve}");
        assert_eq!(imported.address, kp.address, "{curve}");

        // Wrong parameter set must not import (derived pubkey differs).
        let wrong = match curve {
            CurveType::MlKem512 => CurveType::MlKem768,
            _ => CurveType::MlKem512,
        };
        assert!(
            wallet_keypair_from_private_key(&kp.private_key, wrong).is_err(),
            "{curve} as {wrong}"
        );

        // The wallet encapsulation key decapsulates via the kem facade.
        let seed_hex = extract_raw_key(&kp.private_key).split(':').next().unwrap();
        let seed = hex::decode(seed_hex).unwrap();
        let level = match curve {
            CurveType::MlKem512 => MlKemLevel::MlKem512,
            CurveType::MlKem1024 => MlKemLevel::MlKem1024,
            _ => MlKemLevel::MlKem768,
        };
        let enc = encapsulate_with_level(level, &hex::decode(&kp.public_key).unwrap()).unwrap();
        let dec = decapsulate_with_level(level, &seed, &enc.ciphertext).unwrap();
        assert_eq!(*enc.shared_secret, *dec, "{curve}");
    }
}

#[test]
fn mlkem_wallet_seed_and_mnemonic_derivation() {
    let seed_material = [9u8; 64];
    for curve in [CurveType::MlKem512, CurveType::MlKem768, CurveType::MlKem1024] {
        let a = wallet_keypair_from_seed(&seed_material, curve).unwrap();
        let b = wallet_keypair_from_seed(&seed_material, curve).unwrap();
        assert_eq!(a.public_key, b.public_key, "{curve}");
        assert_eq!(a.address, b.address, "{curve}");
    }

    let phrase = generate_mnemonic(12).unwrap();
    let a = wallet_keypair_from_mnemonic(&phrase, CurveType::MlKem768).unwrap();
    let b = wallet_keypair_from_mnemonic(&phrase, CurveType::MlKem768).unwrap();
    assert_eq!(a.public_key, b.public_key);
    assert_ne!(a.public_key, generate_wallet_keypair(CurveType::MlKem512).unwrap().public_key);
}
