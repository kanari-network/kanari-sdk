// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::hd_wallet;
use laza_crypto::CurveType;
use laza_crypto::keys::extract_raw_key;

#[test]
fn test_derive_supports_post_quantum_curves() {
    // Known BIP-39 test mnemonic (do not use in production)
    let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    let password = "";
    let path = "m/44'/60'/0'/0/0";

    // All curves derive deterministically from mnemonic + path. The path is a
    // domain-separated SHAKE256 label; no BIP32 scalar derivation remains.
    for curve in [
        CurveType::Dilithium2,
        CurveType::Dilithium3,
        CurveType::Dilithium5,
        CurveType::SphincsPlusSha256Robust,
        CurveType::FnDsa512,
        CurveType::FnDsa1024,
        CurveType::Ed25519Dilithium3,
        CurveType::K256Dilithium3,
    ] {
        let kp = hd_wallet::derive_keypair_from_path(mnemonic, password, path, curve)
            .unwrap_or_else(|e| panic!("{curve} HD derivation should succeed: {e:?}"));
        assert_eq!(kp.curve_type, curve);
        assert!(kp.address.starts_with("0x"));

        // Deterministic: same inputs reproduce the same keypair
        let kp2 = hd_wallet::derive_keypair_from_path(mnemonic, password, path, curve).unwrap();
        assert_eq!(kp.address, kp2.address, "{curve} derivation not deterministic");

        // Path-sensitive: a different path yields a different key
        let other =
            hd_wallet::derive_keypair_from_path(mnemonic, password, "m/44'/60'/0'/0/1", curve)
                .unwrap();
        assert_ne!(kp.address, other.address, "{curve} derivation is not path-sensitive");
    }
}

#[test]
fn test_classical_hd_paths_are_domain_separated_per_curve() {
    let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    let path = "m/44'/637'/0'/0/0";

    let k256 = hd_wallet::derive_keypair_from_path(mnemonic, "", path, CurveType::K256).unwrap();
    let p256 = hd_wallet::derive_keypair_from_path(mnemonic, "", path, CurveType::P256).unwrap();
    let ed25519 =
        hd_wallet::derive_keypair_from_path(mnemonic, "", path, CurveType::Ed25519).unwrap();

    let k256_raw = extract_raw_key(k256.private_key.as_str());
    let p256_raw = extract_raw_key(p256.private_key.as_str());
    let ed25519_raw = extract_raw_key(ed25519.private_key.as_str());

    assert_ne!(k256_raw, p256_raw, "K256/P256 path seeds must be distinct");
    assert_ne!(k256_raw, ed25519_raw, "K256/Ed25519 path seeds must be distinct");
    assert_ne!(p256_raw, ed25519_raw, "P256/Ed25519 path seeds must be distinct");

    // Every curve stays path-sensitive under the unified domain.
    for curve in [CurveType::P256, CurveType::Ed25519] {
        let first = hd_wallet::derive_keypair_from_path(mnemonic, "", path, curve).unwrap();
        let second =
            hd_wallet::derive_keypair_from_path(mnemonic, "", "m/44'/637'/0'/0/1", curve).unwrap();
        assert_ne!(first.address, second.address, "{curve} HD path binding is missing");
    }
}
